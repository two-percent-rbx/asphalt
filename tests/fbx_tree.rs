//! FBX models rbx-fbx exported from an instance tree, which sync reads back as
//! that tree.

use assert_fs::{fixture::ChildPath, prelude::*};
use common::Project;
use predicates::{prelude::PredicateBooleanExt, str::contains};
use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{Content, Variant, Vector3},
};
use std::{collections::BTreeMap, fs, io::Cursor};
use toml::toml;

mod common;

fn config() -> toml::Table {
    toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
    }
}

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

/// A 1 by 1 PNG of the colour `red`, 0, 0.
fn image(red: u8) -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(1, 1, image::Rgba([red, 0, 0, 255]));
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    bytes.into_inner()
}

/// A tree rbx-fbx exports: a model named `gear` holding a folder, a MeshPart
/// for each of `parts`, a name and the id of its mesh, and a block with a
/// decal of the image `rbxassetid://40`.
struct Gear {
    dom: WeakDom,
    parts: Vec<(&'static str, u64)>,
    /// What each part's mesh URI starts with, before its id
    scheme: &'static str,
}

impl Gear {
    fn new(parts: &[(&'static str, u64)]) -> Self {
        Self::with_scheme(parts, "rbxassetid://")
    }

    fn with_scheme(parts: &[(&'static str, u64)], scheme: &'static str) -> Self {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.insert(
            dom.root_ref(),
            InstanceBuilder::new("Model").with_name("gear"),
        );
        let folder = dom.insert(root, InstanceBuilder::new("Folder").with_name("Labels"));
        dom.insert(
            folder,
            InstanceBuilder::new("StringValue")
                .with_name("Label")
                .with_property("Value", "gear"),
        );
        for (name, id) in parts {
            dom.insert(
                root,
                InstanceBuilder::new("MeshPart")
                    .with_name(*name)
                    .with_property("Size", Vector3::new(1.0, 1.0, 0.5))
                    .with_property("InitialSize", Vector3::new(1.0, 1.0, 0.5))
                    .with_property("MeshContent", Content::from_uri(format!("{scheme}{id}"))),
            );
        }
        let wall = dom.insert(root, InstanceBuilder::new("Part").with_name("Wall"));
        dom.insert(
            wall,
            InstanceBuilder::new("Decal")
                .with_name("Sign")
                .with_property("TextureContent", Content::from_uri("rbxassetid://40")),
        );
        Self {
            dom,
            parts: parts.to_vec(),
            scheme,
        }
    }

    fn root(&self) -> rbx_dom_weak::types::Ref {
        self.dom.root().children()[0]
    }

    fn rbxm(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        rbx_binary::to_writer(&mut bytes, &self.dom, &[self.root()]).unwrap();
        bytes
    }

    fn fbx(&self) -> Vec<u8> {
        let mut assets = rbx_fbx::Assets::new();
        for (_, id) in &self.parts {
            assets.0.insert(
                rbx_fbx::AssetKey::Uri(format!("{}{id}", self.scheme)),
                triangle(*id as f32),
            );
        }
        assets
            .0
            .insert(rbx_fbx::AssetKey::Uri("rbxassetid://40".into()), image(40));
        rbx_fbx::tree_to_fbx(&self.dom, &[self.root()], &assets).unwrap()
    }
}

/// Changes one character of the first `count` values that follow `key` and
/// are hashes, 64 hex digits, as editing in Blender changes the hash rbx-fbx
/// reads a file unchanged by.
fn change_hashes(fbx: &[u8], key: &[u8], count: usize) -> Vec<u8> {
    let mut fbx = fbx.to_vec();
    let mut at = 0;
    for _ in 0..count {
        let found = fbx[at..]
            .windows(key.len())
            .position(|window| window == key)
            .expect("the FBX has the key");
        let start = at + found + key.len();
        let hash = fbx[start..]
            .windows(64)
            .position(|window| window.iter().all(u8::is_ascii_hexdigit))
            .expect("a hash follows the key");
        let byte = &mut fbx[start + hash];
        *byte = if *byte == b'0' { b'1' } else { b'0' };
        at = start + hash + 64;
    }
    fbx
}

fn with_new_meshes(fbx: &[u8], count: usize) -> Vec<u8> {
    change_hashes(fbx, b"roblox_mesh_hash", count)
}

fn with_new_image(fbx: &[u8]) -> Vec<u8> {
    change_hashes(fbx, b"TextureContent;rbxassetid://40;", 1)
}

/// The names of the instances rbx-fbx reads a new file for from `fbx`.
fn new_file_owners(fbx: &[u8]) -> Vec<String> {
    let tree = rbx_fbx::fbx_to_tree(fbx, &BTreeMap::new(), "gear").unwrap();
    tree.files()
        .iter()
        .filter(|file| !file.is_unchanged)
        .map(|file| tree.dom().get_by_ref(file.instance).unwrap().name.clone())
        .collect()
}

fn add_gear(project: &Project, fbx: &[u8]) -> ChildPath {
    let file = project.dir.child("input/models/gear.fbx");
    file.write_binary(fbx).unwrap();
    file
}

fn model_file(project: &Project) -> ChildPath {
    project.dir.child("output/assets/models/gear.rbxm")
}

fn read_model(path: &ChildPath) -> WeakDom {
    rbx_binary::from_reader(fs::read(path).unwrap().as_slice()).unwrap()
}

fn property(dom: &WeakDom, name: &str, property: &str) -> Variant {
    let instance = dom
        .descendants()
        .find(|instance| instance.name == name)
        .unwrap_or_else(|| panic!("no instance is named {name}"));
    instance
        .properties
        .get(&property.into())
        .unwrap_or_else(|| panic!("{name} has no {property}"))
        .clone()
}

fn uri(dom: &WeakDom, name: &str, name_of_property: &str) -> String {
    match property(dom, name, name_of_property) {
        Variant::Content(content) => content.as_uri().unwrap().to_string(),
        other => panic!("{name}.{name_of_property} is {other:?}"),
    }
}

/// The files in the project's folder in the content folder, which is only
/// made once a file is written there.
fn content_files(project: &Project) -> Vec<String> {
    let Some(folder) = content_folder(project) else {
        return Vec::new();
    };
    let mut names: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name != ".asphalt-local")
        .collect();
    names.sort();
    names
}

fn content_folder(project: &Project) -> Option<std::path::PathBuf> {
    let mut folders: Vec<_> = fs::read_dir(project.content.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(folders.len() <= 1, "{folders:?}");
    folders.pop()
}

fn cloud_sync(project: &Project) -> assert_cmd::assert::Assert {
    project
        .run()
        .args(["sync", "--api-key", "test", "-v"])
        .assert()
}

fn lockfile(project: &Project) -> toml::Table {
    let path = project.dir.child("asphalt.lock.toml");
    toml::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn hash(path: &ChildPath) -> String {
    blake3::hash(&fs::read(path).unwrap()).to_string()
}

#[test]
fn local_syncs_an_exported_tree_to_the_exact_tree() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5), ("Hilt", 6)]);
    add_gear(&project, &gear.fbx());

    project.run().args(["sync", "local"]).assert().success();

    let built = fs::read(model_file(&project)).unwrap();
    let comparison = rbx_fbx::compare_model_files(&gear.rbxm(), &built).unwrap();
    assert!(
        comparison.differences.is_empty(),
        "{:?}",
        comparison.differences
    );
    assert!(comparison.instances >= 6, "{}", comparison.instances);
    let dom = read_model(&model_file(&project));
    assert_eq!(uri(&dom, "Blade", "MeshContent"), "rbxassetid://5");
    assert_eq!(uri(&dom, "Hilt", "MeshContent"), "rbxassetid://6");
    assert_eq!(uri(&dom, "Sign", "TextureContent"), "rbxassetid://40");
    assert!(content_files(&project).is_empty());
    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("models.gear :: Model"));
}

#[test]
fn local_writes_the_new_files_of_a_tree_to_the_content_folder() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5), ("Hilt", 6)]);
    let fbx = with_new_image(&with_new_meshes(&gear.fbx(), 1));
    let new = new_file_owners(&fbx);
    assert_eq!(new.len(), 2, "{new:?}");
    add_gear(&project, &fbx);

    project.run().args(["sync", "local"]).assert().success();

    let content = content_folder(&project).unwrap();
    let content_name = content.file_name().unwrap().to_string_lossy().to_string();
    let files = content_files(&project);
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(
        files.iter().any(|file| file.ends_with(".mesh")),
        "{files:?}"
    );
    assert!(files.iter().any(|file| file.ends_with(".png")), "{files:?}");

    let dom = read_model(&model_file(&project));
    for (name, property) in [
        ("Blade", "MeshContent"),
        ("Hilt", "MeshContent"),
        ("Sign", "TextureContent"),
    ] {
        let uri = uri(&dom, name, property);
        if new.iter().any(|owner| owner == name) {
            let file = uri
                .strip_prefix(&format!("rbxasset://{content_name}/"))
                .unwrap_or_else(|| panic!("{name} reads {uri}"));
            assert!(files.contains(&file.to_string()), "{file} wasn't written");
        } else {
            assert!(uri.starts_with("rbxassetid://"), "{name} reads {uri}");
        }
    }
}

#[test]
fn cloud_does_not_upload_an_unchanged_tree() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5), ("Hilt", 6)]);
    let source = add_gear(&project, &gear.fbx());

    cloud_sync(&project)
        .success()
        .stderr(contains("Uploading").not())
        .stderr(contains("Downloading").not());

    let dom = read_model(&model_file(&project));
    assert_eq!(uri(&dom, "Blade", "MeshContent"), "rbxassetid://5");
    assert_eq!(uri(&dom, "Hilt", "MeshContent"), "rbxassetid://6");
    assert_eq!(uri(&dom, "Sign", "TextureContent"), "rbxassetid://40");
    let lockfile = lockfile(&project);
    let is_locked = lockfile
        .get("inputs")
        .and_then(|inputs| inputs.get("assets"))
        .and_then(|assets| assets.get(hash(&source)))
        .is_some();
    assert!(!is_locked, "{lockfile}");

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .success()
        .stderr(contains(
            "Dry run: model models/gear.fbx wouldn't be uploaded",
        ));
}

#[test]
fn cloud_uploads_a_tree_with_a_new_mesh_and_takes_roblox_s() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5), ("Hilt", 6)]);
    let fbx = with_new_meshes(&gear.fbx(), 1);
    let new = new_file_owners(&fbx);
    let [new] = &new[..] else {
        panic!("{new:?} aren't one new mesh");
    };
    let (kept, kept_id) = if new == "Blade" {
        ("Hilt", 6)
    } else {
        ("Blade", 5)
    };
    let source = add_gear(&project, &fbx);

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .failure()
        .stderr(contains("Dry run: model models/gear.fbx would be uploaded"));

    cloud_sync(&project)
        .success()
        .stderr(contains("Uploading models/gear.fbx"))
        .stderr(contains("Downloading what Roblox made of models/gear.fbx"));

    let dom = read_model(&model_file(&project));
    let new_uri = uri(&dom, new, "MeshContent");
    assert!(new_uri.starts_with("rbxassetid://"), "{new_uri}");
    assert_ne!(new_uri, "rbxassetid://5");
    assert_ne!(new_uri, "rbxassetid://6");
    assert_eq!(
        uri(&dom, kept, "MeshContent"),
        format!("rbxassetid://{kept_id}")
    );
    let Variant::Vector3(size) = property(&dom, new, "InitialSize") else {
        panic!("{new} has no InitialSize");
    };
    let Variant::Vector3(kept_size) = property(&dom, kept, "InitialSize") else {
        panic!("{kept} has no InitialSize");
    };
    assert!((size.x - kept_size.x * 100.0).abs() < 1e-3, "{size:?}");

    let lockfile = lockfile(&project);
    let entry = &lockfile["inputs"]["assets"][&hash(&source)];
    let parts = entry["parts"].as_table().unwrap();
    assert_eq!(parts.keys().collect::<Vec<_>>(), vec![new]);
    assert_eq!(parts[new]["mesh_id"].as_str(), Some(new_uri.as_str()));

    let first = fs::read(model_file(&project)).unwrap();
    cloud_sync(&project)
        .success()
        .stderr(contains("Uploading").not())
        .stderr(contains("Downloading").not());
    assert_eq!(first, fs::read(model_file(&project)).unwrap());
}

#[test]
fn cloud_refuses_new_meshes_it_cannot_tell_apart_before_uploading() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5), ("Blade", 6)]);
    add_gear(&project, &with_new_meshes(&gear.fbx(), 2));

    cloud_sync(&project)
        .failure()
        .stderr(contains("models/gear.fbx can't be synced to the cloud"))
        .stderr(contains("in the node Blade, which 2 mesh nodes"))
        .stderr(contains("Uploading").not());
}

#[test]
fn cloud_refuses_a_new_image_before_uploading() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5)]);
    add_gear(&project, &with_new_image(&gear.fbx()));

    cloud_sync(&project)
        .failure()
        .stderr(contains("has a new image for TextureContent"))
        .stderr(contains("Uploading").not());
}

/// The FBX with its image's bytes taken out, as Blender exports it without
/// Embed Textures: the `Video`'s `Content` node, renamed to a name as long, is
/// no longer read. Its file is then named beside the FBX.
fn without_embedded_image(fbx: &[u8]) -> Vec<u8> {
    let content = b"\x07ContentR";
    let found: Vec<usize> = fbx
        .windows(content.len())
        .enumerate()
        .filter(|(_, window)| window == content)
        .map(|(at, _)| at)
        .collect();
    assert_eq!(found.len(), 1);
    let mut fbx = fbx.to_vec();
    fbx[found[0] + 7] = b'x';
    fbx
}

#[test]
fn cloud_uploads_a_mesh_kept_from_the_content_folder() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::with_scheme(&[("Blade", 5)], "rbxasset://.asphalt-gear-0123abcd/");
    add_gear(&project, &gear.fbx());

    cloud_sync(&project)
        .success()
        .stderr(contains("Uploading models/gear.fbx"));
    let dom = read_model(&model_file(&project));
    let uri = uri(&dom, "Blade", "MeshContent");
    assert!(uri.starts_with("rbxassetid://"), "{uri}");
}

#[test]
fn local_rewrites_a_mesh_kept_from_the_content_folder() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::with_scheme(&[("Blade", 5)], "rbxasset://.asphalt-gear-0123abcd/");
    add_gear(&project, &gear.fbx());

    project.run().args(["sync", "local"]).assert().success();
    let content = content_folder(&project).unwrap();
    let content_name = content.file_name().unwrap().to_string_lossy().to_string();
    let dom = read_model(&model_file(&project));
    let uri = uri(&dom, "Blade", "MeshContent");
    let file = uri
        .strip_prefix(&format!("rbxasset://{content_name}/"))
        .unwrap_or_else(|| panic!("Blade reads {uri}"));
    assert!(content_files(&project).contains(&file.to_string()));
}

#[test]
fn dry_run_refuses_new_meshes_it_cannot_tell_apart() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5), ("Blade", 6)]);
    add_gear(&project, &with_new_meshes(&gear.fbx(), 2));

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .failure()
        .stderr(contains("models/gear.fbx can't be synced to the cloud"))
        .stderr(contains("in the node Blade, which 2 mesh nodes"));
}

#[test]
fn local_without_the_content_folder_says_why_new_meshes_are_left_out() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5), ("Blade", 6)]);
    add_gear(&project, &with_new_meshes(&gear.fbx(), 2));

    project
        .run()
        .env(
            "ASPHALT_CONTENT_PATH",
            project.content.path().join("missing"),
        )
        .args(["sync", "local"])
        .assert()
        .success()
        .stderr(contains("models/gear.fbx is left out"))
        .stderr(contains("in the node Blade, which 2 mesh nodes"));
    model_file(&project).assert(predicates::path::missing());
}

#[test]
fn an_image_in_the_fbm_folder_is_read_with_the_fbx_and_not_synced_alone() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5)]);
    let fbx = without_embedded_image(&gear.fbx());
    let [name] = &rbx_fbx::fbx_files_needed(&fbx).unwrap()[..] else {
        panic!("the FBX names one image beside it");
    };
    add_gear(&project, &fbx);
    let beside = project.dir.child("input/models/gear.fbm").child(name);
    beside.write_binary(&image(99)).unwrap();

    project.run().args(["sync", "local"]).assert().success();

    let content = content_folder(&project).unwrap();
    let content_name = content.file_name().unwrap().to_string_lossy().to_string();
    let dom = read_model(&model_file(&project));
    let uri = uri(&dom, "Sign", "TextureContent");
    let file = uri
        .strip_prefix(&format!("rbxasset://{content_name}/"))
        .unwrap_or_else(|| panic!("Sign reads {uri}"));
    assert_eq!(fs::read(content.join(file)).unwrap(), image(99));
    assert_eq!(content_files(&project), vec![file.to_string()]);
    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("gear.fbm").not())
        .assert(contains(name.as_str()).not());

    cloud_sync(&project)
        .failure()
        .stderr(contains("has a new image for TextureContent"))
        .stderr(contains("Uploading").not());
}

/// The FBX with the node of the second mesh named `name` renamed to the
/// name Blender gives it on import, `numbered`, which is as long, and that
/// mesh's hash changed, as editing it in Blender would leave it.
fn with_numbered_new_mesh(fbx: &[u8], name: &str, numbered: &str) -> Vec<u8> {
    assert_eq!(name.len(), numbered.len());
    let node = [name.as_bytes(), b"\x00\x01Model"].concat();
    let found: Vec<usize> = fbx
        .windows(node.len())
        .enumerate()
        .filter(|(_, window)| *window == node)
        .map(|(at, _)| at)
        .collect();
    assert_eq!(found.len(), 2, "the FBX has two mesh nodes named {name}");
    let mut fbx = fbx.to_vec();
    fbx[found[1]..found[1] + name.len()].copy_from_slice(numbered.as_bytes());
    let (before, after) = fbx.split_at(found[1]);
    [before, &with_new_meshes(after, 1)].concat()
}

#[test]
fn cloud_takes_the_mesh_of_a_numbered_node_that_shares_its_part_s_name() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Wrap.001", 5), ("Wrap.001", 6)]);
    let fbx = with_numbered_new_mesh(&gear.fbx(), "Wrap.001", "Wrap.002");
    assert_eq!(
        rbx_fbx::fbx_mesh_nodes(&fbx)
            .unwrap()
            .into_iter()
            .map(|node| node.name)
            .collect::<Vec<_>>(),
        ["Wrap.001", "Wrap.002", "Wall", "Sign"]
    );
    let tree = rbx_fbx::fbx_to_tree(&fbx, &BTreeMap::new(), "gear").unwrap();
    let meshes: Vec<_> = tree
        .files()
        .iter()
        .filter(|file| file.name.ends_with(".mesh"))
        .map(|file| {
            let name = &tree.dom().get_by_ref(file.instance).unwrap().name;
            (
                name.as_str(),
                file.node.as_str(),
                file.is_unchanged,
                file.previous.clone().unwrap(),
            )
        })
        .collect();
    let [kept, edited] = &meshes[..] else {
        panic!("{meshes:?} aren't two meshes");
    };
    assert_eq!((kept.0, kept.1, kept.2), ("Wrap.001", "Wrap.001", true));
    assert_eq!(
        (edited.0, edited.1, edited.2),
        ("Wrap.001", "Wrap.002", false)
    );
    let source = add_gear(&project, &fbx);

    cloud_sync(&project)
        .success()
        .stderr(contains("Uploading models/gear.fbx"))
        .stderr(contains("Downloading what Roblox made of models/gear.fbx"));

    let dom = read_model(&model_file(&project));
    let uris: Vec<_> = dom
        .descendants()
        .filter(|instance| instance.class == "MeshPart")
        .map(|part| match part.properties.get(&"MeshContent".into()) {
            Some(Variant::Content(content)) => content.as_uri().unwrap().to_string(),
            other => panic!("{} has no MeshContent: {other:?}", part.name),
        })
        .collect();
    let lockfile = lockfile(&project);
    let parts = lockfile["inputs"]["assets"][&hash(&source)]["parts"]
        .as_table()
        .unwrap();
    assert_eq!(parts.keys().collect::<Vec<_>>(), vec!["Wrap.002"]);
    let new_uri = parts["Wrap.002"]["mesh_id"].as_str().unwrap();
    assert_ne!(new_uri, kept.3);
    assert_ne!(new_uri, edited.3);
    let mut expected = vec![kept.3.clone(), new_uri.to_string()];
    let mut uris = uris;
    expected.sort();
    uris.sort();
    assert_eq!(uris, expected);
}

#[test]
fn cloud_refuses_a_new_mesh_whose_name_an_unchanged_one_shares() {
    let project = Project::new();
    project.write_config(config());
    let gear = Gear::new(&[("Blade", 5), ("Blade", 6)]);
    add_gear(&project, &with_new_meshes(&gear.fbx(), 1));

    cloud_sync(&project)
        .failure()
        .stderr(contains("in the node Blade, which 2 mesh nodes"))
        .stderr(contains("Uploading").not());
}
