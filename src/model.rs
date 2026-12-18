//! Instance trees that rbx-fbx reads from FBX models, and the meshes Roblox
//! made of the same FBX when it was uploaded.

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
                    fbx_path.display()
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
/// is uploaded, in a MeshPart named as the part is.
#[derive(Debug, Clone)]
pub struct NewMesh {
    /// Its index in [`Tree::files`]
    pub file: usize,
    /// The part's name, which keys it in [`RobloxParts`]
    pub name: String,
}

/// The new files, each a mesh of a MeshPart of a name no other has, which is
/// what Roblox's model of the uploaded FBX can give the ids of. An error
/// names each file that isn't.
pub fn new_meshes(tree: &Tree, new: &[usize]) -> anyhow::Result<Vec<NewMesh>> {
    let mut meshes = Vec::new();
    let mut problems = Vec::new();
    let mut names = HashMap::<&str, usize>::new();
    for &index in new {
        let file = &tree.files()[index];
        let path = tree.path(file.instance);
        let instance = tree
            .dom()
            .get_by_ref(file.instance)
            .context("Failed to get a file's instance")?;
        if extension(file) != "mesh" {
            problems.push(format!(
                "{path} has a new image for {}, and only sync local writes a model's images",
                file.property
            ));
            continue;
        }
        if instance.class != "MeshPart" {
            problems.push(format!(
                "{path} is a {} with a new mesh, and only a MeshPart's is taken from Roblox's import",
                instance.class
            ));
            continue;
        }
        *names.entry(instance.name.as_str()).or_default() += 1;
        meshes.push(NewMesh {
            file: index,
            name: instance.name.clone(),
        });
    }
    let mut shared: Vec<_> = names
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(name, _)| name)
        .collect();
    shared.sort_unstable();
    for name in shared {
        problems.push(format!(
            "more than one MeshPart with a new mesh is named {name}, and Roblox's import names its parts after them, so they can't be told apart: rename them"
        ));
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("; "));
    }
    Ok(meshes)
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

/// The name of the FBX node rbx-fbx writes for an instance named `name`.
fn node_name(name: &str) -> String {
    name.replace('\0', "_")
}

/// `name` without the `.001` Blender adds to a name another object has.
fn without_blender_number(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, digits))
            if digits.len() >= 3 && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            stem
        }
        _ => name,
    }
}

/// Finds Roblox's MeshPart for each new mesh in what Roblox made of the
/// uploaded FBX. Roblox names each after the mesh's node, which rbx-fbx names
/// after the part, and Blender may number where another object has its name.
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
        let node = node_name(&mesh.name);
        let exact: Vec<_> = roblox_parts
            .iter()
            .filter(|part| part.name == node)
            .collect();
        let candidates = if exact.is_empty() {
            roblox_parts
                .iter()
                .filter(|part| without_blender_number(&part.name) == node)
                .collect()
        } else {
            exact
        };
        let roblox_part = match candidates[..] {
            [part] => part,
            [] => {
                problems.push(format!("it has no MeshPart named {node}"));
                continue;
            }
            _ => {
                let mut names: Vec<_> = candidates.iter().map(|part| part.name.as_str()).collect();
                names.sort_unstable();
                problems.push(format!(
                    "it has {} MeshParts for {node}: {}",
                    candidates.len(),
                    names.join(", ")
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

    /// The FBX with each mesh's hash changed, as a mesh edited in Blender has
    /// another, so rbx-fbx reads each as new.
    fn with_new_meshes(fbx: &[u8]) -> Vec<u8> {
        let key = b"roblox_mesh_hash";
        let mut fbx = fbx.to_vec();
        let mut at = 0;
        while let Some(found) = fbx[at..]
            .windows(key.len())
            .position(|window| window == key)
        {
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

    fn watch() -> Tree {
        build(
            include_bytes!("../tests/assets/fbx/rigged_watch.fbx"),
            &BTreeMap::new(),
            "watch",
        )
        .unwrap()
    }

    fn meshes(tree: &Tree) -> Vec<NewMesh> {
        new_meshes(tree, &new_files(tree)).unwrap()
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
    fn matches_a_part_blender_numbered() {
        let tree = watch();
        let name = meshes(&tree)[0].name.clone();
        let mut roblox = roblox_model(&tree, None);
        let referent = roblox
            .descendants()
            .find(|instance| instance.name == name)
            .unwrap()
            .referent();
        roblox.get_by_ref_mut(referent).unwrap().name = format!("{name}.001");
        let matched = match_roblox_parts(&tree, &meshes(&tree), &roblox).unwrap();
        assert!(matched.parts.contains_key(&name));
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
        let fbx = with_new_meshes(&export(&dom, root, &parts));
        let mut tree = build(&fbx, &BTreeMap::new(), "gear").unwrap();
        let new = keep_unchanged(&mut tree);
        assert_eq!(new.len(), 1);
        let meshes = new_meshes(&tree, &new).unwrap();
        assert_eq!(meshes[0].name, "Blade");
        assert_eq!(tree.files()[0].previous.as_deref(), Some("rbxassetid://5"));
    }

    #[test]
    fn refuses_new_meshes_roblox_would_name_alike() {
        let parts = [("Blade", 5), ("Blade", 6)];
        let (dom, root) = gear("gear", &parts);
        let fbx = with_new_meshes(&export(&dom, root, &parts));
        let tree = build(&fbx, &BTreeMap::new(), "gear").unwrap();
        let err = new_meshes(&tree, &new_files(&tree)).unwrap_err();
        assert!(err.to_string().contains("named Blade"), "{err}");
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
}
