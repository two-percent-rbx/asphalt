//! A model with skinned meshes, uploaded to a stand-in for Roblox.

use assert_cmd::assert::Assert;
use assert_fs::{fixture::ChildPath, prelude::*};
use common::Project;
use predicates::{path::exists, prelude::PredicateBooleanExt, str::contains};
use rbx_dom_weak::{WeakDom, types::Variant};
use std::{collections::BTreeMap, fs};
use toml::toml;

mod common;
#[path = "common/skinned.rs"]
mod fixture;

/// A project of the model `fbx` and of one without skins.
fn project(fbx: &[u8]) -> Project {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
    });
    let beast = project.dir.child("input/beast.fbx");
    beast.write_binary(fbx).unwrap();
    project.add_file_at("input/watch.fbx", "fbx/rigged_watch.fbx");
    project
}

fn output(project: &Project, name: &str) -> ChildPath {
    project.dir.child(format!("output/assets/{name}.rbxm"))
}

/// A sync to `roblox`, a stand-in.
fn sync(project: &Project, roblox: &str) -> Assert {
    project
        .run()
        .env("ASPHALT_TEST", roblox)
        .args(["sync", "--api-key", "test", "-v"])
        .assert()
}

/// The mesh of each skinned part of a model, by the part's name.
fn skinned_meshes(model: &ChildPath) -> BTreeMap<String, String> {
    let dom: WeakDom = rbx_binary::from_reader(fs::read(model).unwrap().as_slice()).unwrap();
    let property =
        |part: &rbx_dom_weak::Instance, name: &str| part.properties.get(&name.into()).cloned();
    dom.descendants()
        .filter(|part| matches!(property(part, "HasSkinnedMesh"), Some(Variant::Bool(true))))
        .map(|part| {
            let Some(Variant::Content(mesh)) = property(part, "MeshContent") else {
                panic!("{} has no MeshContent", part.name);
            };
            (part.name.clone(), mesh.as_uri().unwrap().to_string())
        })
        .collect()
}

#[test]
fn local_writes_skinned_meshes() {
    let project = project(&fixture::fbx());
    project.run().args(["sync", "local"]).assert().success();

    let meshes = skinned_meshes(&output(&project, "beast"));
    assert!(meshes.keys().eq(fixture::SKINNED), "{meshes:?}");
    for uri in meshes.values() {
        assert!(uri.starts_with("rbxasset://"), "{uri}");
    }
}

#[test]
fn cloud_takes_skinned_meshes_roblox_made_right() {
    let project = project(&fixture::fbx());
    sync(&project, "true")
        .success()
        .stderr(contains("Uploading beast.fbx").count(1))
        .stderr(contains("Downloading Roblox's mesh of LeftWing in beast.fbx").count(1))
        .stderr(contains("Downloading Roblox's mesh of RightWing in beast.fbx").count(1))
        .stderr(contains("Roblox's mesh of Body").not());

    let model = output(&project, "beast");
    let meshes = skinned_meshes(&model);
    assert!(meshes.keys().eq(fixture::SKINNED), "{meshes:?}");
    for uri in meshes.values() {
        assert!(uri.starts_with("rbxassetid://"), "{uri}");
    }

    let written = fs::read(&model).unwrap();
    sync(&project, "true")
        .success()
        .stderr(contains("Uploading").not())
        .stderr(contains("Downloading").not());
    assert_eq!(fs::read(&model).unwrap(), written);
}

#[test]
fn cloud_refuses_skinned_meshes_roblox_made_wrong() {
    for (roblox, why) in [
        ("bones_turned", "is bound turned from how rbx-fbx binds it"),
        ("unskinned", "it isn't skinned to any bone"),
    ] {
        let project = project(&fixture::fbx());
        let refused = || {
            sync(&project, roblox)
                .failure()
                .stderr(contains("Roblox's mesh of the skinned mesh LeftWing isn't"))
                .stderr(contains(why))
        };
        refused()
            .stderr(contains("Uploading beast.fbx").count(1))
            .stderr(contains("Uploading watch.fbx").count(1));
        output(&project, "beast").assert(exists().not());
        output(&project, "watch").assert(exists());

        // It's asked about again, but not uploaded again.
        refused().stderr(contains("Uploading").not());
        output(&project, "beast").assert(exists().not());

        // Nor is it used when a local sync has to go by the lockfile.
        project
            .run()
            .env("ASPHALT_CONTENT_PATH", project.content.path().join("none"))
            .args(["sync", "local"])
            .assert()
            .success()
            .stderr(contains("beast.fbx is left out"));

        sync(&project, "true")
            .success()
            .stderr(contains("Uploading").not());
        output(&project, "beast").assert(exists());
    }
}

#[test]
fn cloud_refuses_a_turned_skinned_mesh_before_uploading() {
    let project = project(&fixture::fbx_turned());
    let why = "The skinned mesh LeftWing is turned";
    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .failure()
        .stderr(contains(why))
        .stderr(contains("model watch.fbx would be uploaded"));
    sync(&project, "true")
        .failure()
        .stderr(contains(why))
        .stderr(contains("Uploading beast.fbx").not());
    output(&project, "beast").assert(exists().not());
    output(&project, "watch").assert(exists());

    // Only the upload can't have it.
    project.run().args(["sync", "local"]).assert().success();
    assert_eq!(skinned_meshes(&output(&project, "beast")).len(), 2);
}
