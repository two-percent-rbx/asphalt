//! Instance trees that rbx-fbx reads from FBX models, and the meshes Roblox
//! made of the same FBX when it was uploaded.

use crate::hash::Hash;
use anyhow::{Context, bail};
use log::warn;
use rbx_dom_weak::{
    WeakDom,
    types::{CFrame, Matrix3, Variant, Vector3},
};
use rbx_fbx::{Tree, TreeFile};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Component, Path, PathBuf},
};

/// What Roblox made of one part of an uploaded FBX model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RobloxPart {
    /// The MeshId of Roblox's MeshPart
    pub mesh_id: String,
    /// The InitialSize of Roblox's MeshPart, the bounds of its mesh, which is
    /// in the FBX's units
    pub initial_size: [f32; 3],
}

/// Roblox's parts of an uploaded FBX model, by name.
pub type RobloxParts = BTreeMap<String, RobloxPart>;

/// Reads the instance tree of an FBX, its one root named `name`. `beside`
/// holds the files [`paths_beside`] finds, by name. An FBX rbx-fbx didn't export, such
/// as a rigged model from Blender, is built as rbx-fbx builds a model of it.
pub fn build(fbx: &[u8], beside: &BTreeMap<String, Vec<u8>>, name: &str) -> anyhow::Result<Tree> {
    let mut tree = rbx_fbx::fbx_to_tree(fbx, beside, name)?;
    let [root] = tree.roots()[..] else {
        bail!(
            "A model needs one root instance, but this one has {}",
            tree.roots().len()
        );
    };
    let instance = tree
        .dom_mut()
        .get_by_ref_mut(root)
        .context("Failed to get the root instance")?;
    if matches!(
        instance.class.as_str(),
        "KeyframeSequence" | "CurveAnimation"
    ) {
        bail!("it's an animation, a {}", instance.class);
    }
    instance.name = name.to_string();
    Ok(tree)
}

/// Where a file an FBX names beside it is: beside the FBX, or else in the
/// `<stem>.fbm` folder Blender copies images into. None for a name that isn't
/// a plain path under the FBX's folder, or a file in neither place.
pub fn beside_path(fbx_path: &Path, name: &str) -> Option<PathBuf> {
    let relative = Path::new(name);
    let is_plain = relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    if !is_plain || name.is_empty() {
        return None;
    }
    let folder = fbx_path.parent().unwrap_or(Path::new(""));
    let beside = folder.join(relative);
    if beside.is_file() {
        return Some(beside);
    }
    let stem = fbx_path.file_stem()?.to_string_lossy();
    let copied = folder.join(format!("{stem}.fbm")).join(relative);
    copied.is_file().then_some(copied)
}

/// The files an FBX names beside it that are there, by name, as
/// [`beside_path`] finds them. Each that isn't is warned of. An FBX that
/// can't be read names none.
pub fn paths_beside(fbx_path: &Path, fbx: &[u8]) -> Vec<(String, PathBuf)> {
    let Ok(names) = rbx_fbx::fbx_files_needed(fbx) else {
        return Vec::new();
    };
    names
        .into_iter()
        .filter_map(|name| match beside_path(fbx_path, &name) {
            Some(path) => Some((name, path)),
            None => {
                warn!(
                    "{} names the file {name:?} beside it, which isn't beside it or in its .fbm folder",
                    fbx_path.file_name().unwrap_or_default().to_string_lossy()
                );
                None
            }
        })
        .collect()
}

/// The URI a file had, where rbx-fbx read it unchanged from that asset and
/// it's an uploaded one. A file from any other URI, such as a path in Studio's
/// content folder that a published game doesn't have, is new.
fn unchanged_uri(file: &TreeFile) -> Option<&str> {
    file.previous
        .as_deref()
        .filter(|uri| file.is_unchanged && uri.starts_with("rbxassetid://"))
}

/// The indices in [`Tree::files`] of the files that are new: those rbx-fbx
/// didn't read unchanged from an asset.
pub fn new_files(tree: &Tree) -> Vec<usize> {
    (0..tree.files().len())
        .filter(|&index| unchanged_uri(&tree.files()[index]).is_none())
        .collect()
}

/// Gives each unchanged file's property the URI it had, and returns the new
/// files, as [`new_files`] does.
pub fn keep_unchanged(tree: &mut Tree) -> Vec<usize> {
    let kept: Vec<_> = tree
        .files()
        .iter()
        .filter_map(|file| {
            unchanged_uri(file).map(|uri| (file.instance, file.property.clone(), uri.to_string()))
        })
        .collect();
    for (instance, property, uri) in kept {
        tree.set_content(instance, &property, &uri);
    }
    new_files(tree)
}

/// The extension of a file of the tree, which rbx-fbx names by its kind:
/// `mesh` for a mesh, or the image's.
pub fn extension(file: &TreeFile) -> &str {
    file.name.rsplit_once('.').map_or("", |(_, ext)| ext)
}

/// A new mesh file of a MeshPart, which Roblox makes a mesh of when the FBX
/// is uploaded, in a MeshPart named after the mesh's node.
#[derive(Debug, Clone)]
pub struct NewMesh {
    /// Its index in [`Tree::files`]
    pub file: usize,
    /// The name of its node in the FBX, which keys it in [`RobloxParts`]
    pub name: String,
}

/// The new meshes among the new files of the tree read from `fbx`, each a
/// mesh of a MeshPart whose node's name no other mesh node in the file has,
/// which is what Roblox's model of the uploaded FBX can give the ids of. A
/// cage's mesh counts among the mesh nodes, as Roblox's import may make a
/// MeshPart of it. An error names each mesh that isn't.
pub fn new_meshes(tree: &Tree, new: &[usize], fbx: &[u8]) -> anyhow::Result<Vec<NewMesh>> {
    let mut node_counts = HashMap::<String, usize>::new();
    for node in rbx_fbx::fbx_mesh_nodes(fbx)? {
        *node_counts.entry(node.name).or_default() += 1;
    }

    let mut meshes = Vec::new();
    let mut problems = Vec::new();
    for &index in new {
        let file = &tree.files()[index];
        if extension(file) != "mesh" {
            continue;
        }
        let path = tree.path(file.instance);
        let instance = tree
            .dom()
            .get_by_ref(file.instance)
            .context("Failed to get a file's instance")?;
        if instance.class != "MeshPart" {
            problems.push(format!(
                "{path} is a {} with a new mesh, and only a MeshPart's is taken from Roblox's import",
                instance.class
            ));
            continue;
        }
        let count = node_counts.get(&file.node).copied().unwrap_or(0);
        if count != 1 {
            problems.push(format!(
                "{path} has a new mesh in the node {}, which {count} mesh nodes in the file are named, and Roblox's import names its MeshParts after them, so it can't be told apart: rename it in Blender",
                file.node
            ));
            continue;
        }
        meshes.push(NewMesh {
            file: index,
            name: file.node.clone(),
        });
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("; "));
    }
    Ok(meshes)
}

/// The extensions of the images Roblox takes as uploads.
const UPLOAD_IMAGE_EXTENSIONS: [&str; 4] = ["png", "jpg", "bmp", "tga"];

/// A new image file of the tree, which is uploaded as an image of its own.
#[derive(Debug, Clone)]
pub struct NewImage {
    /// Its index in [`Tree::files`]
    pub file: usize,
    /// The hash of its bytes, which keys its id in the lockfile
    pub hash: Hash,
    /// The name it's uploaded under, made of the model's, its instance's and
    /// its property's: a file name, never a path
    pub name: String,
}

/// The distinct hashes of the bytes of the new files that aren't meshes, in
/// whatever format.
pub fn image_hashes(tree: &Tree, new: &[usize]) -> Vec<Hash> {
    let mut hashes = Vec::new();
    for &index in new {
        let file = &tree.files()[index];
        if extension(file) == "mesh" {
            continue;
        }
        let hash = Hash::new_from_bytes(&file.bytes);
        if !hashes.contains(&hash) {
            hashes.push(hash);
        }
    }
    hashes
}

/// The new images among the new files of the tree. An error names each that
/// isn't in a format Roblox takes as an upload.
pub fn new_images(tree: &Tree, new: &[usize]) -> anyhow::Result<Vec<NewImage>> {
    let model = match tree.roots() {
        [root] => tree.dom().get_by_ref(*root).map(|root| root.name.as_str()),
        _ => None,
    }
    .context("Failed to get the model's root")?;

    let mut images = Vec::new();
    let mut problems = Vec::new();
    for &index in new {
        let file = &tree.files()[index];
        let extension = extension(file).to_ascii_lowercase();
        if extension == "mesh" {
            continue;
        }
        if !UPLOAD_IMAGE_EXTENSIONS.contains(&extension.as_str()) {
            problems.push(format!(
                "{}'s {} is a new {} image, and Roblox only takes PNG, JPEG, BMP and TGA images",
                tree.path(file.instance),
                file.property,
                if extension.is_empty() {
                    "unnamed"
                } else {
                    &extension
                },
            ));
            continue;
        }
        let instance = tree
            .dom()
            .get_by_ref(file.instance)
            .context("Failed to get a file's instance")?;
        images.push(NewImage {
            file: index,
            hash: Hash::new_from_bytes(&file.bytes),
            name: format!("{model}.{}.{}.{extension}", instance.name, file.property)
                .replace(['/', '\\'], "_"),
        });
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("; "));
    }
    Ok(images)
}

/// Gives each new image the id its hash has in `ids`, which has one for each.
pub fn apply_image_ids(
    tree: &mut Tree,
    images: &[NewImage],
    ids: &HashMap<Hash, u64>,
) -> anyhow::Result<()> {
    for image in images {
        let id = ids
            .get(&image.hash)
            .with_context(|| format!("No id was found for the image {}", image.name))?;
        let file = &tree.files()[image.file];
        let (instance, property) = (file.instance, file.property.clone());
        tree.set_content(instance, &property, &format!("rbxassetid://{id}"));
    }
    Ok(())
}

/// Whether `parts` has a part for each new mesh.
pub fn has_every_part(meshes: &[NewMesh], parts: &RobloxParts) -> bool {
    meshes.iter().all(|mesh| parts.contains_key(&mesh.name))
}

/// Gives each new mesh's part the mesh Roblox made of it.
pub fn apply_roblox_parts(
    tree: &mut Tree,
    meshes: &[NewMesh],
    parts: &RobloxParts,
) -> anyhow::Result<()> {
    for mesh in meshes {
        let part = parts
            .get(&mesh.name)
            .with_context(|| format!("Roblox's model has no part {}", mesh.name))?;
        let file = &tree.files()[mesh.file];
        let (instance, property) = (file.instance, file.property.clone());
        tree.set_content(instance, &property, &part.mesh_id);
        let [x, y, z] = part.initial_size;
        tree.dom_mut()
            .get_by_ref_mut(instance)
            .context("Failed to get a part")?
            .properties
            .insert(
                "InitialSize".into(),
                Variant::Vector3(Vector3::new(x, y, z)),
            );
    }
    Ok(())
}

/// The parts of Roblox's model that match the new meshes, and the names of
/// those turned where the tree's aren't, or the reverse.
#[derive(Debug)]
pub struct Matched {
    pub parts: RobloxParts,
    pub turned: Vec<String>,
}

/// Finds Roblox's MeshPart for each new mesh in what Roblox made of the
/// uploaded FBX, which Roblox names after the mesh's node.
pub fn match_roblox_parts(
    tree: &Tree,
    meshes: &[NewMesh],
    roblox: &WeakDom,
) -> anyhow::Result<Matched> {
    let roblox_parts: Vec<_> = roblox
        .descendants()
        .filter(|instance| instance.class == "MeshPart")
        .collect();

    let mut parts = RobloxParts::new();
    let mut turned = Vec::new();
    let mut problems = Vec::new();

    for mesh in meshes {
        let candidates: Vec<_> = roblox_parts
            .iter()
            .filter(|part| part.name == mesh.name)
            .collect();
        let roblox_part = match candidates[..] {
            [part] => part,
            [] => {
                problems.push(format!("it has no MeshPart named {}", mesh.name));
                continue;
            }
            _ => {
                problems.push(format!(
                    "it has {} MeshParts named {}",
                    candidates.len(),
                    mesh.name
                ));
                continue;
            }
        };

        let mesh_id = mesh_id(&roblox_part.properties)
            .with_context(|| format!("Roblox's part {} has no MeshId", roblox_part.name))?;
        let Some(Variant::Vector3(size)) = roblox_part.properties.get(&"InitialSize".into()) else {
            bail!("Roblox's part {} has no InitialSize", roblox_part.name);
        };

        let own = tree
            .dom()
            .get_by_ref(tree.files()[mesh.file].instance)
            .context("Failed to get the tree's part")?;
        if is_turned(&own.properties) != is_turned(&roblox_part.properties) {
            turned.push(mesh.name.clone());
        }

        parts.insert(
            mesh.name.clone(),
            RobloxPart {
                mesh_id,
                initial_size: [size.x, size.y, size.z],
            },
        );
    }

    if !problems.is_empty() {
        bail!(
            "Roblox's model of the FBX can't give each new mesh its id: {}",
            problems.join("; ")
        );
    }

    Ok(Matched { parts, turned })
}

/// Reads a model file Roblox serves, binary or XML.
pub fn read_roblox_model(data: &[u8]) -> anyhow::Result<WeakDom> {
    if data.starts_with(b"<roblox!") {
        Ok(rbx_binary::from_reader(data).context("Failed to read Roblox's model")?)
    } else {
        Ok(rbx_xml::from_reader(
            data,
            rbx_xml::DecodeOptions::new()
                .property_behavior(rbx_xml::DecodePropertyBehavior::ReadUnknown),
        )
        .context("Failed to read Roblox's model")?)
    }
}

type Properties = rbx_dom_weak::UstrMap<Variant>;

fn mesh_id(properties: &Properties) -> Option<String> {
    let content = match properties.get(&"MeshContent".into()) {
        Some(Variant::Content(content)) => content.as_uri().map(str::to_string),
        _ => None,
    };
    let id = match properties.get(&"MeshId".into()) {
        Some(Variant::ContentId(id)) => Some(id.as_str().to_string()),
        Some(Variant::Content(content)) => content.as_uri().map(str::to_string),
        Some(Variant::String(id)) => Some(id.clone()),
        _ => None,
    };
    content.or(id).filter(|id| !id.is_empty())
}

fn is_turned(properties: &Properties) -> bool {
    match properties.get(&"CFrame".into()) {
        Some(Variant::CFrame(cframe)) => is_turned_cframe(cframe),
        _ => false,
    }
}

fn is_turned_cframe(cframe: &CFrame) -> bool {
    let rows = [
        cframe.orientation.x,
        cframe.orientation.y,
        cframe.orientation.z,
    ];
    let identity = Matrix3::identity();
    let identity = [identity.x, identity.y, identity.z];
    rows.iter().zip(identity).any(|(row, expected)| {
        (row.x - expected.x).abs() > 1e-3
            || (row.y - expected.y).abs() > 1e-3
            || (row.z - expected.z).abs() > 1e-3
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_dom_weak::{
        InstanceBuilder,
        types::{Content, Ref},
    };

    /// A version 2.00 mesh of one triangle, its top corner at `top`.
    fn triangle(top: f32) -> Vec<u8> {
        let mut bytes = b"version 2.00\n".to_vec();
        bytes.extend_from_slice(&12u16.to_le_bytes());
        bytes.extend_from_slice(&[40, 12]);
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        for position in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, top, 0.5]] {
            for value in position.iter().chain(&[0.0, 0.0, 1.0, 0.5, 0.5]) {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes.extend_from_slice(&[127, 0, 0, 127, 255, 255, 255, 255]);
        }
        for index in [0u32, 1, 2] {
            bytes.extend_from_slice(&index.to_le_bytes());
        }
        bytes
    }

    /// A model named `name` of a Folder and a MeshPart for each of `parts`, a
    /// name and the id of its mesh, as an rbx-fbx export of it would be read:
    /// the DOM and its root.
    fn gear(name: &str, parts: &[(&str, u64)]) -> (WeakDom, Ref) {
        gear_with_scheme(name, parts, "rbxassetid://")
    }

    fn gear_with_scheme(name: &str, parts: &[(&str, u64)], scheme: &str) -> (WeakDom, Ref) {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.insert(
            dom.root_ref(),
            InstanceBuilder::new("Model").with_name(name),
        );
        let folder = dom.insert(root, InstanceBuilder::new("Folder").with_name("Parts"));
        dom.insert(
            folder,
            InstanceBuilder::new("StringValue")
                .with_name("Label")
                .with_property("Value", "gear"),
        );
        for (part, id) in parts {
            dom.insert(
                root,
                InstanceBuilder::new("MeshPart")
                    .with_name(*part)
                    .with_property("Size", Vector3::new(1.0, 1.0, 0.5))
                    .with_property("InitialSize", Vector3::new(1.0, 1.0, 0.5))
                    .with_property("MeshContent", Content::from_uri(format!("{scheme}{id}"))),
            );
        }
        (dom, root)
    }

    /// The FBX rbx-fbx exports of the tree, each id's mesh a triangle of its
    /// own.
    fn export(dom: &WeakDom, root: Ref, parts: &[(&str, u64)]) -> Vec<u8> {
        export_with_scheme(dom, root, parts, "rbxassetid://")
    }

    fn export_with_scheme(
        dom: &WeakDom,
        root: Ref,
        parts: &[(&str, u64)],
        scheme: &str,
    ) -> Vec<u8> {
        let mut assets = rbx_fbx::Assets::new();
        for (_, id) in parts {
            assets.0.insert(
                rbx_fbx::AssetKey::Uri(format!("{scheme}{id}")),
                triangle(*id as f32),
            );
        }
        rbx_fbx::tree_to_fbx(dom, &[root], &assets).unwrap()
    }

    /// The FBX with the hash of each of its first `count` meshes changed, as
    /// a mesh edited in Blender has another, so rbx-fbx reads each as new.
    fn with_new_meshes(fbx: &[u8], count: usize) -> Vec<u8> {
        let key = b"roblox_mesh_hash";
        let mut fbx = fbx.to_vec();
        let mut at = 0;
        for _ in 0..count {
            let found = fbx[at..]
                .windows(key.len())
                .position(|window| window == key)
                .expect("the FBX has another mesh");
            let start = at + found + key.len();
            let hash = fbx[start..]
                .windows(64)
                .position(|window| window.iter().all(u8::is_ascii_hexdigit))
                .expect("the hash follows its name");
            let byte = &mut fbx[start + hash];
            *byte = if *byte == b'0' { b'1' } else { b'0' };
            at = start + hash + 64;
        }
        fbx
    }

    const WATCH: &[u8] = include_bytes!("../tests/assets/fbx/rigged_watch.fbx");

    fn watch() -> Tree {
        build(WATCH, &BTreeMap::new(), "watch").unwrap()
    }

    /// The watch's new meshes, every one of its meshes.
    fn meshes(tree: &Tree) -> Vec<NewMesh> {
        new_meshes(tree, &new_files(tree), WATCH).unwrap()
    }

    fn property<'a>(tree: &'a Tree, name: &str, property: &str) -> &'a Variant {
        let instance = tree
            .dom()
            .descendants()
            .find(|instance| instance.name == name)
            .unwrap();
        instance.properties.get(&property.into()).unwrap()
    }

    fn centimetres(size: Vector3) -> Vector3 {
        Vector3::new(size.x * 100.0, size.y * 100.0, size.z * 100.0)
    }

    /// A model as Roblox's import makes one: its parts named after the FBX's
    /// meshes, each with an uploaded mesh and its size in centimetres.
    fn roblox_model(tree: &Tree, turned: Option<&str>) -> WeakDom {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.insert(
            dom.root_ref(),
            InstanceBuilder::new("Model").with_name("watch"),
        );
        for (index, mesh) in meshes(tree).iter().enumerate() {
            let Variant::CFrame(mut cframe) = property(tree, &mesh.name, "CFrame").clone() else {
                panic!("{} has no CFrame", mesh.name);
            };
            let Variant::Vector3(size) = property(tree, &mesh.name, "InitialSize").clone() else {
                panic!("{} has no InitialSize", mesh.name);
            };
            if turned == Some(mesh.name.as_str()) {
                cframe.orientation = if is_turned_cframe(&cframe) {
                    Matrix3::identity()
                } else {
                    Matrix3::new(
                        Vector3::new(0.0, -1.0, 0.0),
                        Vector3::new(1.0, 0.0, 0.0),
                        Vector3::new(0.0, 0.0, 1.0),
                    )
                };
            }
            dom.insert(
                root,
                InstanceBuilder::new("MeshPart")
                    .with_name(mesh.name.as_str())
                    .with_property(
                        "MeshContent",
                        Content::from_uri(format!("rbxassetid://{}", 1000 + index)),
                    )
                    .with_property("InitialSize", centimetres(size))
                    .with_property("CFrame", cframe),
            );
        }
        dom
    }

    #[test]
    fn matches_roblox_parts_by_name() {
        let mut tree = watch();
        let meshes = meshes(&tree);
        assert!(!meshes.is_empty());
        assert_eq!(meshes.len(), tree.files().len());
        let matched = match_roblox_parts(&tree, &meshes, &roblox_model(&tree, None)).unwrap();
        assert!(matched.turned.is_empty(), "{:?}", matched.turned);
        assert!(has_every_part(&meshes, &matched.parts));

        let sizes: Vec<_> = meshes
            .iter()
            .map(|mesh| property(&tree, &mesh.name, "InitialSize").clone())
            .collect();
        apply_roblox_parts(&mut tree, &meshes, &matched.parts).unwrap();
        for (index, mesh) in meshes.iter().enumerate() {
            let Variant::Content(content) = property(&tree, &mesh.name, "MeshContent") else {
                panic!("{} has no MeshContent", mesh.name);
            };
            assert_eq!(
                content.as_uri(),
                Some(format!("rbxassetid://{}", 1000 + index).as_str())
            );
            let Variant::Vector3(size) = sizes[index] else {
                panic!("{} had no InitialSize", mesh.name);
            };
            assert_eq!(
                property(&tree, &mesh.name, "InitialSize"),
                &Variant::Vector3(centimetres(size))
            );
        }
    }

    #[test]
    fn a_model_of_today_builds_as_rbx_fbx_builds_its_model() {
        let fbx = include_bytes!("../tests/assets/fbx/rigged_watch.fbx");
        let mut tree = watch();
        let mut model = rbx_fbx::fbx_to_model(fbx, "watch").unwrap();
        let meshes = meshes(&tree);
        let parts = match_roblox_parts(&tree, &meshes, &roblox_model(&tree, None))
            .unwrap()
            .parts;
        apply_roblox_parts(&mut tree, &meshes, &parts).unwrap();
        for index in 0..model.parts().len() {
            let part = &parts[&model.parts()[index].name];
            model.set_mesh_id(index, &part.mesh_id);
            model.set_initial_size(index, part.initial_size);
        }
        assert_eq!(tree.to_rbxm().unwrap(), model.to_rbxm().unwrap());
    }

    #[test]
    fn reads_a_mesh_id_property() {
        let tree = watch();
        let mut roblox = roblox_model(&tree, None);
        let referents: Vec<Ref> = roblox
            .descendants()
            .filter(|instance| instance.class == "MeshPart")
            .map(|instance| instance.referent())
            .collect();
        for referent in referents {
            let instance = roblox.get_by_ref_mut(referent).unwrap();
            instance.properties.remove(&"MeshContent".into());
            instance
                .properties
                .insert("MeshId".into(), Variant::ContentId("rbxassetid://7".into()));
        }
        let matched = match_roblox_parts(&tree, &meshes(&tree), &roblox).unwrap();
        assert!(
            matched
                .parts
                .values()
                .all(|part| part.mesh_id == "rbxassetid://7")
        );
    }

    #[test]
    fn warns_of_a_part_turned_by_the_import() {
        let tree = watch();
        let name = meshes(&tree)[0].name.clone();
        let matched =
            match_roblox_parts(&tree, &meshes(&tree), &roblox_model(&tree, Some(&name))).unwrap();
        assert_eq!(matched.turned, vec![name]);
    }

    #[test]
    fn does_not_take_a_part_of_another_name() {
        let tree = watch();
        let name = meshes(&tree)[0].name.clone();
        let mut roblox = roblox_model(&tree, None);
        let referent = roblox
            .descendants()
            .find(|instance| instance.name == name)
            .unwrap()
            .referent();
        roblox.get_by_ref_mut(referent).unwrap().name = format!("{name}.001");
        let err = match_roblox_parts(&tree, &meshes(&tree), &roblox).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("no MeshPart named {name}")),
            "{err}"
        );
    }

    #[test]
    fn refuses_a_roblox_model_without_a_part() {
        let tree = watch();
        let mut roblox = roblox_model(&tree, None);
        let name = meshes(&tree)[0].name.clone();
        let referent = roblox
            .descendants()
            .find(|instance| instance.name == name)
            .unwrap()
            .referent();
        roblox.destroy(referent);
        let err = match_roblox_parts(&tree, &meshes(&tree), &roblox).unwrap_err();
        assert!(err.to_string().contains(&name), "{err}");
    }

    #[test]
    fn has_every_part_needs_each_name() {
        let tree = watch();
        let meshes = meshes(&tree);
        let mut parts = match_roblox_parts(&tree, &meshes, &roblox_model(&tree, None))
            .unwrap()
            .parts;
        parts.remove(&meshes[0].name);
        assert!(!has_every_part(&meshes, &parts));
        assert!(apply_roblox_parts(&mut watch(), &meshes, &parts).is_err());
    }

    #[test]
    fn an_exported_tree_keeps_the_ids_of_its_unchanged_meshes() {
        let parts = [("Blade", 5), ("Hilt", 6)];
        let (dom, root) = gear("gear", &parts);
        let fbx = export(&dom, root, &parts);
        let mut tree = build(&fbx, &BTreeMap::new(), "gear").unwrap();
        assert_eq!(tree.files().len(), 2);
        assert!(keep_unchanged(&mut tree).is_empty());
        let comparison = rbx_fbx::compare_models(&dom, root, tree.dom(), tree.roots()[0]);
        assert!(
            comparison.differences.is_empty(),
            "{:?}",
            comparison.differences
        );
        for (name, id) in parts {
            assert_eq!(
                property(&tree, name, "MeshContent"),
                &Variant::Content(Content::from_uri(format!("rbxassetid://{id}")))
            );
        }
    }

    #[test]
    fn an_edited_mesh_is_new() {
        let parts = [("Blade", 5)];
        let (dom, root) = gear("gear", &parts);
        let fbx = with_new_meshes(&export(&dom, root, &parts), 1);
        let mut tree = build(&fbx, &BTreeMap::new(), "gear").unwrap();
        let new = keep_unchanged(&mut tree);
        assert_eq!(new.len(), 1);
        let meshes = new_meshes(&tree, &new, &fbx).unwrap();
        assert_eq!(meshes[0].name, "Blade");
        assert_eq!(tree.files()[0].previous.as_deref(), Some("rbxassetid://5"));
    }

    #[test]
    fn refuses_a_new_mesh_whose_node_another_mesh_shares() {
        let parts = [("Blade", 5), ("Blade", 6)];
        let (dom, root) = gear("gear", &parts);
        let fbx = with_new_meshes(&export(&dom, root, &parts), 1);
        let tree = build(&fbx, &BTreeMap::new(), "gear").unwrap();
        let new = new_files(&tree);
        assert_eq!(new.len(), 1);
        let err = new_meshes(&tree, &new, &fbx).unwrap_err();
        assert!(
            err.to_string()
                .contains("in the node Blade, which 2 mesh nodes"),
            "{err}"
        );
    }

    #[test]
    fn refuses_an_animation() {
        let err = build(
            include_bytes!("../tests/assets/fbx/prime.fbx"),
            &BTreeMap::new(),
            "prime",
        )
        .unwrap_err();
        assert!(err.to_string().contains("animation"), "{err}");
    }

    #[test]
    fn names_the_root_after_the_file() {
        let parts = [("Blade", 5)];
        let (dom, root) = gear("Gear", &parts);
        let tree = build(&export(&dom, root, &parts), &BTreeMap::new(), "sword").unwrap();
        let root = tree.dom().get_by_ref(tree.roots()[0]).unwrap();
        assert_eq!(root.name, "sword");
    }

    #[test]
    fn only_an_uploaded_mesh_is_kept() {
        let parts = [("Blade", 5)];
        let scheme = "rbxasset://.asphalt-gear-0123abcd/";
        let (dom, root) = gear_with_scheme("gear", &parts, scheme);
        let fbx = export_with_scheme(&dom, root, &parts, scheme);
        let mut tree = build(&fbx, &BTreeMap::new(), "gear").unwrap();
        assert!(tree.files()[0].is_unchanged);
        assert_eq!(keep_unchanged(&mut tree), vec![0]);
    }

    #[test]
    fn a_file_beside_the_fbx_comes_before_its_fbm_folder() {
        let folder = assert_fs::TempDir::new().unwrap();
        let fbx = folder.path().join("gear.fbx");
        let fbm = folder.path().join("gear.fbm");
        std::fs::create_dir_all(&fbm).unwrap();
        std::fs::write(fbm.join("a.png"), b"copied").unwrap();
        std::fs::write(fbm.join("b.png"), b"copied").unwrap();
        std::fs::write(folder.path().join("a.png"), b"beside").unwrap();

        assert_eq!(
            beside_path(&fbx, "a.png"),
            Some(folder.path().join("a.png"))
        );
        assert_eq!(beside_path(&fbx, "b.png"), Some(fbm.join("b.png")));
        assert_eq!(beside_path(&fbx, "c.png"), None);
        assert_eq!(beside_path(&fbx, ""), None);
        assert_eq!(beside_path(&fbx, "../a.png"), None);
        assert_eq!(beside_path(&fbx, "gear.fbm/../a.png"), None);
        let outside = folder.path().join("a.png");
        assert_eq!(beside_path(&fbx, &outside.to_string_lossy()), None);
    }

    #[test]
    fn finds_an_image_the_fbx_does_not_embed() {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.insert(
            dom.root_ref(),
            InstanceBuilder::new("Model").with_name("signs"),
        );
        let wall = dom.insert(root, InstanceBuilder::new("Part").with_name("Wall"));
        dom.insert(
            wall,
            InstanceBuilder::new("Decal")
                .with_name("Sign")
                .with_property("TextureContent", Content::from_uri("rbxassetid://40")),
        );
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(1, 1, image::Rgba([40, 0, 0, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut assets = rbx_fbx::Assets::new();
        assets.0.insert(
            rbx_fbx::AssetKey::Uri("rbxassetid://40".into()),
            png.into_inner(),
        );
        let mut fbx = rbx_fbx::tree_to_fbx(&dom, &[root], &assets).unwrap();
        // The image's Content node, renamed to a name as long, isn't read, as
        // Blender's export without Embed Textures leaves it.
        let content = b"\x07ContentR";
        let at = fbx
            .windows(content.len())
            .position(|window| window == content)
            .unwrap();
        fbx[at + 7] = b'x';

        let folder = assert_fs::TempDir::new().unwrap();
        let path = folder.path().join("signs.fbx");
        assert!(paths_beside(&path, &fbx).is_empty());
        let names = rbx_fbx::fbx_files_needed(&fbx).unwrap();
        let [name] = &names[..] else {
            panic!("{names:?} isn't one image");
        };
        let fbm = folder.path().join("signs.fbm");
        std::fs::create_dir_all(&fbm).unwrap();
        std::fs::write(fbm.join(name), b"image").unwrap();
        assert_eq!(
            paths_beside(&path, &fbx),
            vec![(name.clone(), fbm.join(name))]
        );
    }

    /// A 1 by 1 PNG of the colour `red`, 0, 0.
    fn png(red: u8) -> Vec<u8> {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(1, 1, image::Rgba([red, 0, 0, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        png.into_inner()
    }

    /// The FBX of a model `signs` of three decals, two of them of the image
    /// `rbxassetid://40`, with the hash of each image changed, as editing it
    /// in Blender would leave it: every image is new.
    fn signs() -> Vec<u8> {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.insert(
            dom.root_ref(),
            InstanceBuilder::new("Model").with_name("signs"),
        );
        let wall = dom.insert(root, InstanceBuilder::new("Part").with_name("Wall"));
        for (name, id) in [("Sign", 40), ("Poster", 40), ("Banner", 41)] {
            dom.insert(
                wall,
                InstanceBuilder::new("Decal").with_name(name).with_property(
                    "TextureContent",
                    Content::from_uri(format!("rbxassetid://{id}")),
                ),
            );
        }
        let mut assets = rbx_fbx::Assets::new();
        for id in [40, 41] {
            assets.0.insert(
                rbx_fbx::AssetKey::Uri(format!("rbxassetid://{id}")),
                png(id as u8),
            );
        }
        let fbx = rbx_fbx::tree_to_fbx(&dom, &[root], &assets).unwrap();
        let key = b"TextureContent;rbxassetid://";
        let mut fbx = fbx;
        let mut at = 0;
        for _ in 0..3 {
            let found = fbx[at..]
                .windows(key.len())
                .position(|window| window == key)
                .expect("the FBX has another image");
            let start = at + found + key.len();
            let hash = fbx[start..]
                .windows(64)
                .position(|window| window.iter().all(u8::is_ascii_hexdigit))
                .expect("the hash follows its id");
            let byte = &mut fbx[start + hash];
            *byte = if *byte == b'0' { b'1' } else { b'0' };
            at = start + hash + 64;
        }
        fbx
    }

    #[test]
    fn a_new_image_is_uploaded_under_a_name_of_its_model_and_property() {
        let fbx = signs();
        let mut tree = build(&fbx, &BTreeMap::new(), "signs").unwrap();
        let new = keep_unchanged(&mut tree);
        assert_eq!(new.len(), 3);
        assert!(new_meshes(&tree, &new, &fbx).unwrap().is_empty());

        let images = new_images(&tree, &new).unwrap();
        let mut names: Vec<_> = images.iter().map(|image| image.name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "signs.Banner.TextureContent.png",
                "signs.Poster.TextureContent.png",
                "signs.Sign.TextureContent.png",
            ]
        );
        let hash_of = |name: &str| {
            images
                .iter()
                .find(|image| image.name.contains(name))
                .unwrap()
                .hash
        };
        assert_eq!(hash_of("Sign"), hash_of("Poster"));
        assert_ne!(hash_of("Sign"), hash_of("Banner"));
        assert_eq!(hash_of("Sign"), Hash::new_from_bytes(&png(40)));
    }

    #[test]
    fn a_new_image_takes_the_id_its_hash_has() {
        let fbx = signs();
        let mut tree = build(&fbx, &BTreeMap::new(), "signs").unwrap();
        let new = keep_unchanged(&mut tree);
        let images = new_images(&tree, &new).unwrap();
        let ids = HashMap::from([
            (Hash::new_from_bytes(&png(40)), 7),
            (Hash::new_from_bytes(&png(41)), 8),
        ]);

        apply_image_ids(&mut tree, &images, &ids).unwrap();

        let uri = |name| property(&tree, name, "TextureContent").clone();
        for (name, id) in [("Sign", 7), ("Poster", 7), ("Banner", 8)] {
            assert_eq!(
                uri(name),
                Variant::Content(Content::from_uri(format!("rbxassetid://{id}")))
            );
        }

        let err = apply_image_ids(&mut tree, &images, &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("No id was found"), "{err}");
    }

    #[test]
    fn a_name_made_of_a_path_is_a_file_name() {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.insert(
            dom.root_ref(),
            InstanceBuilder::new("Model").with_name("signs"),
        );
        let wall = dom.insert(root, InstanceBuilder::new("Part").with_name("Wall"));
        dom.insert(
            wall,
            InstanceBuilder::new("Decal")
                .with_name("a/b\\c")
                .with_property("TextureContent", Content::from_uri("rbxassetid://40")),
        );
        let mut assets = rbx_fbx::Assets::new();
        assets
            .0
            .insert(rbx_fbx::AssetKey::Uri("rbxassetid://40".into()), png(40));
        let mut fbx = rbx_fbx::tree_to_fbx(&dom, &[root], &assets).unwrap();
        let at = fbx
            .windows(b"TextureContent;rbxassetid://40;".len())
            .position(|window| window == b"TextureContent;rbxassetid://40;")
            .unwrap()
            + b"TextureContent;rbxassetid://40;".len();
        fbx[at] = if fbx[at] == b'0' { b'1' } else { b'0' };

        let tree = build(&fbx, &BTreeMap::new(), "signs").unwrap();
        let images = new_images(&tree, &new_files(&tree)).unwrap();
        assert_eq!(images[0].name, "signs.a_b_c.TextureContent.png");
    }
}
