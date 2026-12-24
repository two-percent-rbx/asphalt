use assert_fs::{fixture::ChildPath, prelude::*};
use common::Project;
use predicates::{
    Predicate,
    prelude::{PredicateBooleanExt, predicate},
    str::contains,
};
use std::{fs, path::Path};
use toml::toml;

mod common;

fn hash(path: &ChildPath) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&fs::read(path).unwrap());
    hasher.finalize().to_string()
}

fn hash_as_asset_id(path: &ChildPath) -> i64 {
    let hash = blake3::hash(&fs::read(path).unwrap());
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&hash.as_bytes()[..8]);
    bytes[0] &= 0x7f;
    u64::from_be_bytes(bytes) as i64
}

fn toml_eq(expected: toml::Value) -> impl Predicate<Path> {
    predicate::function(move |path: &Path| {
        let contents = fs::read_to_string(path).unwrap();
        let actual: toml::Value = toml::from_str(&contents).unwrap();
        actual == expected
    })
}

#[test]
fn missing_config_fails() {
    Project::new()
        .run()
        .args(["sync", "--target", "debug"])
        .assert()
        .failure();
}

#[test]
fn debug_creates_output() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 1234

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
        bleed = false
    });
    let test_file = project.add_file("test1.png");

    project.run().args(["sync", "debug"]).assert().success();

    project
        .dir
        .child(".asphalt-debug/test1.png")
        .assert(predicate::path::eq_file(test_file.path()));
}

#[test]
fn debug_web_assets() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"

        [inputs.assets.web]
        "existing.png" = { id = 1234 }
    });

    project.run().args(["sync", "debug"]).assert().success();

    project
        .dir
        .child("output/assets.luau")
        .assert(contains("existing.png"))
        .assert(contains("1234"));
}

#[test]
fn cloud_output_and_lockfile() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
    });
    let test_file = project.add_file("test1.png");

    project
        .run()
        .args(["sync", "--api-key", "test"])
        .assert()
        .success();

    project.dir.child("asphalt.lock.toml").assert(toml_eq({
        let mut table = toml::Table::new();
        table.insert("version".into(), 2.into());

        table.insert("inputs".into(), {
            let mut inputs = toml::Table::new();
            inputs.insert("assets".into(), {
                let mut assets = toml::Table::new();
                assets.insert(hash(&test_file), {
                    let mut entry = toml::Table::new();
                    entry.insert("asset_id".into(), hash_as_asset_id(&test_file).into());
                    entry.into()
                });
                assets.into()
            });
            inputs.into()
        });

        table.into()
    }));
}

#[test]
fn cloud_first_run_codegen_includes_dupes() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
    });

    let unique = project.add_file_at("input/unique.png", "test1.png");
    let duped = project.add_file_at("input/dupe1.jpg", "test2.jpg");
    project.add_file_at("input/dupe2.jpg", "test2.jpg");

    project
        .run()
        .args(["sync", "--api-key", "test"])
        .assert()
        .success();

    project
        .dir
        .child("output/assets.luau")
        .assert(contains(format!(
            "[\"unique.png\"] = \"rbxassetid://{}\"",
            hash_as_asset_id(&unique)
        )))
        .assert(contains(format!(
            "[\"dupe1.jpg\"] = \"rbxassetid://{}\"",
            hash_as_asset_id(&duped)
        )))
        .assert(contains(format!(
            "[\"dupe2.jpg\"] = \"rbxassetid://{}\"",
            hash_as_asset_id(&duped)
        )));
}

#[test]
fn dry_run_none() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
    });

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .success()
        .stderr(contains("No new assets"));
}

#[test]
fn dry_run_1_new() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
    });
    project.add_file("test1.png");

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .failure()
        .stderr(contains("1 new assets"));
}

#[test]
fn dry_run_1_new_1_old() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
    });
    let old_file = project.add_file("test1.png");
    project.add_file("test2.jpg");

    project.write_lockfile({
        let mut table = toml::Table::new();
        table.insert("version".into(), 2.into());

        table.insert("inputs".into(), {
            let mut inputs = toml::Table::new();
            inputs.insert("assets".into(), {
                let mut assets = toml::Table::new();
                assets.insert(hash(&old_file), {
                    let mut entry = toml::Table::new();
                    entry.insert("asset_id".into(), toml::Value::Integer(1));
                    entry.into()
                });
                assets.into()
            });
            inputs.into()
        });

        table
    });

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .failure()
        .stderr(contains("1 new assets"));
}

#[test]
fn dry_run_2_old() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
    });
    let old_file_1 = project.add_file("test1.png");
    let old_file_2 = project.add_file("test2.jpg");

    project.write_lockfile({
        let mut table = toml::Table::new();
        table.insert("version".into(), 2.into());

        table.insert("inputs".into(), {
            let mut inputs = toml::Table::new();
            inputs.insert("assets".into(), {
                let mut assets = toml::Table::new();
                assets.insert(hash(&old_file_1), {
                    let mut entry = toml::Table::new();
                    entry.insert("asset_id".into(), toml::Value::Integer(1));
                    entry.into()
                });
                assets.insert(hash(&old_file_2), {
                    let mut entry = toml::Table::new();
                    entry.insert("asset_id".into(), toml::Value::Integer(1));
                    entry.into()
                });
                assets.into()
            });
            inputs.into()
        });

        table
    });

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .success()
        .stderr(contains("No new assets"));
}

#[test]
fn dry_run_brace_glob_matches_assets() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "assets/{images,sounds}/**"
        output_path = "output"
    });

    project.add_file_at("assets/images/test1.png", "test1.png");
    project.add_file_at("assets/sounds/test2.jpg", "test2.jpg");

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .failure()
        .stderr(contains("2 new assets"));
}

#[test]
fn brace_glob_sync_does_not_wipe_lockfile() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "assets/{images,sounds}/**"
        output_path = "output"
        bleed = false
    });

    let image = project.add_file_at("assets/images/test1.png", "test1.png");
    let sound = project.add_file_at("assets/sounds/test2.jpg", "test2.jpg");

    let expected = {
        let mut table = toml::Table::new();
        table.insert("version".into(), 2.into());

        table.insert("inputs".into(), {
            let mut inputs = toml::Table::new();
            inputs.insert("assets".into(), {
                let mut assets = toml::Table::new();
                assets.insert(hash(&image), {
                    let mut entry = toml::Table::new();
                    entry.insert("asset_id".into(), toml::Value::Integer(1));
                    entry.into()
                });
                assets.insert(hash(&sound), {
                    let mut entry = toml::Table::new();
                    entry.insert("asset_id".into(), toml::Value::Integer(2));
                    entry.into()
                });
                assets.into()
            });
            inputs.into()
        });

        table
    };

    project.write_lockfile(expected.clone());

    project.run().args(["sync"]).assert().success();

    project
        .dir
        .child("asphalt.lock.toml")
        .assert(toml_eq(expected.into()));
}

#[test]
fn fbx_animation_converts_to_keyframe_sequence() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
        fbx_animations = "input/animations/**/*.fbx"
    });
    let source = project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "debug"]).assert().success();

    let output = project.dir.child(".asphalt-debug/animations/prime.fbx");
    let dom = rbx_binary::from_reader(fs::read(&output).unwrap().as_slice()).unwrap();
    let sequence = dom.get_by_ref(dom.root().children()[0]).unwrap();
    assert_eq!(sequence.class, "KeyframeSequence");
    assert_eq!(sequence.name, "prime");

    project
        .run()
        .args(["sync", "--api-key", "test"])
        .assert()
        .success();

    let lockfile: toml::Table =
        toml::from_str(&fs::read_to_string(project.dir.child("asphalt.lock.toml")).unwrap())
            .unwrap();
    let assets = lockfile["inputs"]["assets"].as_table().unwrap();
    assert_eq!(assets.len(), 1);
    assert!(
        assets.contains_key(&hash(&output)),
        "The lockfile keys the converted KeyframeSequence"
    );
    assert!(!assets.contains_key(&hash(&source)));

    project
        .dir
        .child("output/assets.luau")
        .assert(contains("animations/prime.fbx"));
}

#[test]
fn fbx_animation_converts_the_same_every_run() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
        fbx_animations = "input/**/*.fbx"
    });
    project.add_file_at("input/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "debug"]).assert().success();
    let first = fs::read(project.dir.child(".asphalt-debug/prime.fbx")).unwrap();

    project.run().args(["sync", "debug"]).assert().success();
    let second = fs::read(project.dir.child(".asphalt-debug/prime.fbx")).unwrap();

    assert!(first == second, "Two runs converted the FBX differently");
}

#[test]
fn fbx_outside_fbx_animations_is_a_model() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
        fbx_animations = "input/animations/**/*.fbx"
    });
    let source = project.add_file_at("input/models/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "debug"]).assert().success();

    project
        .dir
        .child(".asphalt-debug/models/prime.fbx")
        .assert(predicate::path::eq_file(source.path()));

    project
        .run()
        .args(["sync", "--api-key", "test"])
        .assert()
        .success();

    let lockfile: toml::Table =
        toml::from_str(&fs::read_to_string(project.dir.child("asphalt.lock.toml")).unwrap())
            .unwrap();
    assert!(
        lockfile["inputs"]["assets"]
            .as_table()
            .unwrap()
            .contains_key(&hash(&source))
    );
}

const MODEL_XML: &str = r#"<roblox version="4">
	<Item class="Model" referent="RBX0">
		<Properties>
			<string name="Name">Saved Name</string>
		</Properties>
		<Item class="Part" referent="RBX1">
			<Properties>
				<string name="Name">Handle</string>
			</Properties>
		</Item>
	</Item>
</roblox>"#;

fn local_config() -> toml::Table {
    toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
        fbx_animations = "input/animations/**/*.fbx"
    }
}

fn add_models(project: &Project) {
    project
        .dir
        .child("input/models/hero.rbxmx")
        .write_str(MODEL_XML)
        .unwrap();

    let dom = rbx_xml::from_reader(MODEL_XML.as_bytes(), Default::default()).unwrap();
    let mut binary = Vec::new();
    rbx_binary::to_writer(&mut binary, &dom, dom.root().children()).unwrap();
    project
        .dir
        .child("input/models/tool.rbxm")
        .write_binary(&binary)
        .unwrap();
}

fn read_root(path: &ChildPath) -> (String, String) {
    let dom = rbx_binary::from_reader(fs::read(path).unwrap().as_slice()).unwrap();
    let [root] = dom.root().children() else {
        panic!("{} has more than one root", path.display());
    };
    let root = dom.get_by_ref(*root).unwrap();
    (root.class.to_string(), root.name.to_string())
}

#[test]
fn local_writes_instances_named_after_their_files() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    add_models(&project);

    project
        .run()
        .env_remove("ASPHALT_API_KEY")
        .args(["sync", "local"])
        .assert()
        .success();

    let folder = project.dir.child("output/assets");
    assert_eq!(
        read_root(&folder.child("animations/prime.rbxm")),
        ("KeyframeSequence".into(), "prime".into())
    );
    assert_eq!(
        read_root(&folder.child("models/hero.rbxm")),
        ("Model".into(), "hero".into())
    );
    assert_eq!(
        read_root(&folder.child("models/tool.rbxm")),
        ("Model".into(), "tool".into())
    );

    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("WaitForChild").not())
        .assert(contains(
            "[\"animations/prime.fbx\"] = animations.prime :: KeyframeSequence,",
        ))
        .assert(contains("[\"models/hero.rbxmx\"] = models.hero :: Model,"))
        .assert(contains("[\"models/tool.rbxm\"] = models.tool :: Model,"));
}

#[test]
fn local_keeps_the_keys_of_cloud() {
    let project = Project::new();
    let mut config = local_config();
    config.insert(
        "codegen".into(),
        toml! {
            style = "nested"
            strip_extensions = true
            typescript = true
        }
        .into(),
    );
    project.write_config(config);
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "local"]).assert().success();

    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("prime = animations.prime :: KeyframeSequence,"));
    project
        .dir
        .child("output/assets/index.d.ts")
        .assert(contains("prime: KeyframeSequence"));

    project
        .run()
        .args(["sync", "--api-key", "test"])
        .assert()
        .success();

    project
        .dir
        .child("output/assets.luau")
        .assert(contains("prime = \"rbxassetid://"));
    project
        .dir
        .child("output/assets")
        .assert(predicate::path::missing());
    project
        .dir
        .child("output/assets.d.ts")
        .assert(contains("prime: string"));
}

fn cloud_sync(project: &Project) -> assert_cmd::assert::Assert {
    project.run().args(["sync", "--api-key", "test"]).assert()
}

fn typescript_config() -> toml::Table {
    let mut config = local_config();
    config.insert(
        "codegen".into(),
        toml! {
            style = "nested"
            strip_extensions = true
            typescript = true
        }
        .into(),
    );
    config
}

#[test]
fn cloud_deletes_a_stale_folder_module() {
    let project = Project::new();
    project.write_config(typescript_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    add_models(&project);
    project.run().args(["sync", "local"]).assert().success();

    let folder = project.dir.child("output/assets");
    folder.child("init.luau").assert(predicate::path::exists());
    folder.child("index.d.ts").assert(predicate::path::exists());

    cloud_sync(&project).success();

    folder.assert(predicate::path::missing());
    project
        .dir
        .child("output/assets.luau")
        .assert(predicate::path::exists());
    project
        .dir
        .child("output/assets.d.ts")
        .assert(predicate::path::exists());
}

#[test]
fn local_deletes_a_stale_generated_file() {
    let project = Project::new();
    project.write_config(typescript_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    cloud_sync(&project).success();
    project
        .dir
        .child("output/assets.luau")
        .assert(predicate::path::exists());
    project
        .dir
        .child("output/assets.d.ts")
        .assert(predicate::path::exists());

    project.run().args(["sync", "local"]).assert().success();

    project
        .dir
        .child("output/assets.luau")
        .assert(predicate::path::missing());
    project
        .dir
        .child("output/assets.d.ts")
        .assert(predicate::path::missing());
    project
        .dir
        .child("output/assets/init.luau")
        .assert(predicate::path::exists());
    project
        .dir
        .child("output/assets/index.d.ts")
        .assert(contains("prime: KeyframeSequence"));
}

#[test]
fn local_keeps_a_stale_file_it_did_not_generate() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    let handmade = project.dir.child("output/assets.luau");
    handmade.write_str("return 'mine'").unwrap();

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .success()
        .stderr(contains("wasn't written by Asphalt"));

    handmade.assert("return 'mine'");
    project
        .dir
        .child("output/assets/init.luau")
        .assert(predicate::path::exists());
}

#[test]
fn local_does_not_overwrite_an_init_module_it_did_not_generate() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    let handmade = project.dir.child("output/assets/init.luau");
    handmade.write_str("return 'mine'").unwrap();

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("is in the way"));

    handmade.assert("return 'mine'");
}

#[test]
fn cloud_keeps_the_files_in_a_folder_module_it_did_not_write() {
    let project = Project::new();
    project.write_config(typescript_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    project.run().args(["sync", "local"]).assert().success();

    let folder = project.dir.child("output/assets");
    folder.child("notes.txt").write_str("mine").unwrap();
    folder
        .child("animations/handmade.rbxm")
        .write_str("mine too")
        .unwrap();

    cloud_sync(&project)
        .success()
        .stderr(contains("still holds files Asphalt didn't write"))
        .stderr(contains("notes.txt"));

    folder.child("notes.txt").assert("mine");
    folder.child("animations/handmade.rbxm").assert("mine too");
    folder
        .child("animations/prime.rbxm")
        .assert(predicate::path::missing());
    folder.child("init.luau").assert(predicate::path::missing());
    folder
        .child("index.d.ts")
        .assert(predicate::path::missing());
    folder
        .child(".asphalt-local")
        .assert(predicate::path::missing());
    project
        .dir
        .child("output/assets.luau")
        .assert(predicate::path::exists());
}

#[test]
fn local_keeps_the_files_in_a_folder_module_it_did_not_write() {
    let project = Project::new();
    project.write_config(typescript_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    cloud_sync(&project).success();

    let folder = project.dir.child("output/assets");
    folder.child("notes.txt").write_str("mine").unwrap();

    project.run().args(["sync", "local"]).assert().success();

    folder.child("notes.txt").assert("mine");
    folder
        .child("animations/prime.rbxm")
        .assert(predicate::path::exists());
    project
        .dir
        .child("output/assets.luau")
        .assert(predicate::path::missing());
}

#[test]
fn cloud_does_not_delete_through_a_link_out_of_a_folder_module() {
    let project = Project::new();
    project.write_config(local_config());
    add_models(&project);
    project.run().args(["sync", "local"]).assert().success();

    let outside = project.dir.child("outside");
    let victim = outside.child("victim.rbxm");
    victim.write_str("not asphalt's").unwrap();
    let folder = project.dir.child("output/assets");
    link_dir(
        &project
            .dir
            .path()
            .join("output")
            .join("assets")
            .join("animations"),
        outside.path(),
    );
    folder
        .child(".asphalt-local")
        .write_str(r#"{"files":["animations/victim.rbxm"]}"#)
        .unwrap();

    cloud_sync(&project)
        .failure()
        .stderr(contains("resolves to outside"));

    victim.assert("not asphalt's");
}

#[test]
fn cloud_does_not_delete_a_folder_module_that_is_a_link() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    let outside = project.dir.child("outside");
    let victim = outside.child("init.luau");
    victim
        .write_str("-- This file is automatically @generated by Asphalt.\nreturn 1")
        .unwrap();
    fs::create_dir_all(project.dir.path().join("output")).unwrap();
    link_dir(
        &project.dir.path().join("output").join("assets"),
        outside.path(),
    );

    cloud_sync(&project)
        .failure()
        .stderr(contains("is a link, so Asphalt won't write through it"));

    victim.assert(predicate::path::exists());
}

#[test]
fn local_does_not_write_through_a_folder_module_that_is_a_link() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    let outside = project.dir.child("outside");
    fs::create_dir_all(outside.path()).unwrap();
    fs::create_dir_all(project.dir.path().join("output")).unwrap();
    link_dir(
        &project.dir.path().join("output").join("assets"),
        outside.path(),
    );

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("is a link, so Asphalt won't write through it"));

    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn local_refuses_init_as_the_output_basename() {
    let project = Project::new();
    let mut config = local_config();
    config["inputs"]["assets"]
        .as_table_mut()
        .unwrap()
        .insert("output_basename".into(), "Init".into());
    project.write_config(config);
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    let module = project.dir.child("output/init.luau");
    module
        .write_str("-- This file is automatically @generated by Asphalt.\nreturn 1")
        .unwrap();

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("output_basename can't be init"));

    module.assert(predicate::path::exists());
    project
        .dir
        .child("output/Init")
        .assert(predicate::path::missing());
}

#[test]
fn local_deletes_a_stale_generated_file_before_it_writes_the_module() {
    let project = Project::new();
    project.write_config(local_config());
    let animation = project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    cloud_sync(&project).success();
    fs::remove_file(animation.path()).unwrap();

    // Nothing is left to generate, so the sync ends before it writes code.
    project.run().args(["sync", "local"]).assert().success();

    project
        .dir
        .child("output/assets.luau")
        .assert(predicate::path::missing());
    project
        .dir
        .child("output/assets/.asphalt-local")
        .assert(predicate::path::exists());
}

#[test]
fn local_ignores_the_lockfile_ids_of_instances() {
    let project = Project::new();
    let mut config = local_config();
    config.insert(
        "codegen".into(),
        toml! {
            style = "nested"
            strip_extensions = true
            typescript = true
        }
        .into(),
    );
    project.write_config(config);
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    add_models(&project);
    project
        .run()
        .args(["sync", "--api-key", "test"])
        .assert()
        .success();
    let lockfile = fs::read(project.dir.child("asphalt.lock.toml")).unwrap();

    project
        .dir
        .child("input/models/new.rbxmx")
        .write_str(&MODEL_XML.replace("Handle", "Blade"))
        .unwrap();
    project.run().args(["sync", "local"]).assert().success();

    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("local animations = script.animations\n"))
        .assert(contains("local models = script.models\n"))
        .assert(contains("prime = animations.prime :: KeyframeSequence,"))
        .assert(contains("hero = models.hero :: Model,"))
        .assert(contains("new = models.new :: Model,"))
        .assert(contains("is_studio").not())
        .assert(contains("rbxassetid").not());
    project
        .dir
        .child("output/assets/index.d.ts")
        .assert(contains("prime: KeyframeSequence\n"))
        .assert(contains("new: Model\n"));
    assert_eq!(
        fs::read(project.dir.child("asphalt.lock.toml")).unwrap(),
        lockfile
    );
}

#[test]
fn local_writes_other_assets_to_the_content_folder() {
    let project = Project::new();
    project.write_config(local_config());
    let sound = project.add_file_at("input/sounds/hit.ogg", "test1.png");
    project.add_file_at("input/sounds/new.ogg", "test2.jpg");

    let lockfile = {
        let mut table = toml::Table::new();
        table.insert("version".into(), 2.into());
        table.insert("inputs".into(), {
            let mut inputs = toml::Table::new();
            inputs.insert("assets".into(), {
                let mut assets = toml::Table::new();
                assets.insert(hash(&sound), {
                    let mut entry = toml::Table::new();
                    entry.insert("asset_id".into(), toml::Value::Integer(777));
                    entry.into()
                });
                assets.into()
            });
            inputs.into()
        });
        table
    };
    project.write_lockfile(lockfile.clone());

    project.run().args(["sync", "local"]).assert().success();

    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("[\"sounds/hit.ogg\"] = \"rbxasset://.asphalt-"))
        .assert(contains("[\"sounds/new.ogg\"] = \"rbxasset://.asphalt-"))
        .assert(contains("is_studio").not())
        .assert(contains("rbxassetid").not())
        .assert(contains("script.").not());

    project
        .dir
        .child("asphalt.lock.toml")
        .assert(toml_eq(lockfile.into()));
}

#[test]
fn local_does_not_write_a_lockfile() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "local"]).assert().success();

    project
        .dir
        .child("asphalt.lock.toml")
        .assert(predicate::path::missing());
}

#[test]
fn local_deletes_instances_of_removed_files() {
    let project = Project::new();
    project.write_config(local_config());
    let animation = project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    add_models(&project);

    project.run().args(["sync", "local"]).assert().success();

    let folder = project.dir.child("output/assets");
    folder.child("notes.txt").write_str("kept").unwrap();
    fs::remove_file(animation.path()).unwrap();
    fs::remove_file(project.dir.child("input/models/tool.rbxm").path()).unwrap();

    project.run().args(["sync", "local"]).assert().success();

    folder
        .child("animations")
        .assert(predicate::path::missing());
    folder
        .child("models/tool.rbxm")
        .assert(predicate::path::missing());
    folder
        .child("models/hero.rbxm")
        .assert(predicate::path::exists());
    folder.child("notes.txt").assert(predicate::path::exists());
    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("prime").not());
}

#[test]
fn local_leaves_unchanged_files_alone() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    add_models(&project);

    project.run().args(["sync", "local"]).assert().success();

    let paths = [
        "output/assets/animations/prime.rbxm",
        "output/assets/models/hero.rbxm",
        "output/assets/models/tool.rbxm",
        "output/assets/init.luau",
    ];
    let modified = |path: &str| {
        fs::metadata(project.dir.child(path).path())
            .unwrap()
            .modified()
            .unwrap()
    };
    let before: Vec<_> = paths.iter().map(|path| modified(path)).collect();

    std::thread::sleep(std::time::Duration::from_millis(50));
    project.run().args(["sync", "local"]).assert().success();

    let after: Vec<_> = paths.iter().map(|path| modified(path)).collect();
    assert_eq!(before, after, "A second run rewrote unchanged files");
}

#[test]
fn local_writes_a_folder_module_named_by_the_output_basename() {
    let project = Project::new();
    let mut config = local_config();
    config["inputs"]["assets"]
        .as_table_mut()
        .unwrap()
        .insert("output_basename".into(), "generated".into());
    project.write_config(config);
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "local"]).assert().success();

    project
        .dir
        .child("output/generated/animations/prime.rbxm")
        .assert(predicate::path::exists());
    project
        .dir
        .child("output/generated/init.luau")
        .assert(contains("animations.prime :: KeyframeSequence"));
    project
        .dir
        .child("output/generated/.asphalt-local")
        .assert(contains("animations/prime.rbxm"));
    project
        .dir
        .child("output/assets_local")
        .assert(predicate::path::missing());
    project
        .dir
        .child("output/assets.luau")
        .assert(predicate::path::missing());
}

#[test]
fn local_indexes_names_that_are_not_identifiers_by_brackets() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/my-anims/end.fbx", "fbx/prime.fbx");
    project.run().args(["sync", "local"]).assert().success();
    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains(
            "\"animations/my-anims/end.fbx\"] = animations[\"my-anims\"][\"end\"] :: ",
        ));
}

#[test]
fn local_folder_cannot_overlap_the_input() {
    let project = Project::new();
    let mut config = local_config();
    config["inputs"]["assets"]
        .as_table_mut()
        .unwrap()
        .insert("output_path".into(), "input/generated".into());
    project.write_config(config);

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("Bad folder module"));
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn local_watch_syncs_again_on_change() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    let _child = KillOnDrop(
        std::process::Command::new(assert_cmd::cargo::cargo_bin!())
            .args(["sync", "local", "--watch"])
            .current_dir(project.dir.path())
            .env("ASPHALT_TEST", "true")
            .env(
                "ASPHALT_CONTENT_PATH",
                project.content.path().join("missing"),
            )
            .env_remove("ASPHALT_API_KEY")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );

    let wait_for = |path: &str, should_exist: bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while project.dir.child(path).exists() != should_exist {
            assert!(
                std::time::Instant::now() < deadline,
                "Timed out waiting for {path}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };

    // The watcher starts before the first sync, so it sees every change after it.
    wait_for("output/assets/animations/prime.rbxm", true);

    project.add_file_at("input/animations/second.fbx", "fbx/prime.fbx");
    wait_for("output/assets/animations/second.rbxm", true);

    fs::remove_file(project.dir.child("input/animations/prime.fbx").path()).unwrap();
    wait_for("output/assets/animations/prime.rbxm", false);

    // Only the lockfile changes after this sync, which shows it's watched.
    let sound = project.add_file_at("input/sounds/hit.ogg", "test1.png");
    project.add_file_at("input/animations/third.fbx", "fbx/prime.fbx");
    wait_for("output/assets/animations/third.rbxm", true);
    std::thread::sleep(std::time::Duration::from_millis(500));

    project.write_lockfile({
        let mut table = toml::Table::new();
        table.insert("version".into(), 2.into());
        table.insert("inputs".into(), {
            let mut inputs = toml::Table::new();
            inputs.insert("assets".into(), {
                let mut assets = toml::Table::new();
                assets.insert(hash(&sound), {
                    let mut entry = toml::Table::new();
                    entry.insert("asset_id".into(), toml::Value::Integer(777));
                    entry.into()
                });
                assets.into()
            });
            inputs.into()
        });
        table
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !fs::read_to_string(project.dir.child("output/assets/init.luau").path())
        .unwrap()
        .contains("rbxassetid://777")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "Timed out waiting for the lockfile's id"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn local_keeps_files_it_did_not_write() {
    let project = Project::new();
    project.write_config(local_config());
    let animation = project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "local"]).assert().success();

    let folder = project.dir.child("output/assets");
    let handmade = folder.child("animations/handmade.rbxm");
    handmade.write_str("not asphalt's").unwrap();
    fs::remove_file(animation.path()).unwrap();

    project.run().args(["sync", "local"]).assert().success();

    folder
        .child("animations/prime.rbxm")
        .assert(predicate::path::missing());
    handmade.assert("not asphalt's");
}

#[test]
fn local_refuses_a_folder_of_models_it_did_not_write() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    let handmade = project.dir.child("output/assets/models/handmade.rbxm");
    handmade.write_str("not asphalt's").unwrap();

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("no .asphalt-local"));

    handmade.assert("not asphalt's");
    project
        .dir
        .child("output/assets/animations")
        .assert(predicate::path::missing());
}

#[test]
fn local_does_not_overwrite_a_file_it_did_not_write() {
    let project = Project::new();
    project.write_config(local_config());

    project.run().args(["sync", "local"]).assert().success();

    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    let handmade = project.dir.child("output/assets/animations/prime.rbxm");
    handmade.write_str("not asphalt's").unwrap();

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("is in the way"));

    handmade.assert("not asphalt's");
}

#[test]
fn local_folder_cannot_be_shared() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.animations]
        path = "animations/**/*"
        output_path = "output"
        output_basename = "shared"

        [inputs.models]
        path = "models/**/*"
        output_path = "output"
        output_basename = "shared"
    });

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("can't overlap the folder module of input"));
}

#[test]
fn local_folder_cannot_overlap_another_input() {
    let project = Project::new();
    project.write_config(toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.animations]
        path = "animations/**/*"
        output_path = "Models/generated"

        [inputs.models]
        path = "models/**/*.rbxm"
        output_path = "output"
    });

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("can't overlap the path of input models"));
}

#[test]
fn local_refuses_a_manifest_that_lists_files_outside_its_folder() {
    let project = Project::new();
    project.write_config(local_config());
    let animation = project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "local"]).assert().success();
    fs::remove_file(animation.path()).unwrap();

    let victims = [
        project.dir.child("victim.rbxm"),
        project.dir.child("src/server.luau"),
        project.dir.child("src/back.rbxm"),
        project.dir.child("output/assets.rbxm"),
    ];
    for victim in &victims {
        victim.write_str("not asphalt's").unwrap();
    }

    let folder = project.dir.child("output/assets");
    let manifest = folder.child(".asphalt-local");
    let attacks = [
        "../../victim.rbxm",
        "../../src/server.luau",
        "..\\..\\src\\back.rbxm",
        "animations/../../../src/back.rbxm",
        "../assets.rbxm",
        "./../assets.rbxm",
    ];
    let all_files: Vec<&str> = ["animations/prime.rbxm"]
        .into_iter()
        .chain(attacks)
        .collect();
    let all = serde_json::json!({ "files": all_files });
    let manifests = attacks
        .iter()
        .map(|attack| serde_json::json!({ "files": ["animations/prime.rbxm", attack] }))
        .chain([all]);

    for contents in manifests {
        let contents = contents.to_string();
        manifest.write_str(&contents).unwrap();

        project
            .run()
            .args(["sync", "local"])
            .assert()
            .failure()
            .stderr(contains("isn't the path of a .rbxm file in the folder"));

        for victim in &victims {
            victim.assert("not asphalt's");
        }
        folder
            .child("animations/prime.rbxm")
            .assert(predicate::path::exists());
        manifest.assert(contents.as_str());
    }
}

/// A link from `link` to the directory `target`: a junction on Windows, which
/// needs no privilege, unlike a symbolic link.
fn link_dir(link: &Path, target: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn local_does_not_delete_through_a_link_out_of_its_folder() {
    let project = Project::new();
    project.write_config(local_config());

    project.run().args(["sync", "local"]).assert().success();

    let outside = project.dir.child("outside");
    let victim = outside.child("victim.rbxm");
    victim.write_str("not asphalt's").unwrap();
    let folder = project.dir.child("output/assets");

    link_dir(
        &project
            .dir
            .path()
            .join("output")
            .join("assets")
            .join("animations"),
        outside.path(),
    );

    folder
        .child(".asphalt-local")
        .write_str(r#"{"files":["animations/victim.rbxm"]}"#)
        .unwrap();

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("resolves to outside"));

    victim.assert("not asphalt's");
}

#[test]
fn local_owns_files_written_by_a_sync_that_stopped() {
    let converted = {
        let project = Project::new();
        project.write_config(local_config());
        project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
        project.run().args(["sync", "local"]).assert().success();
        fs::read(project.dir.child("output/assets/animations/prime.rbxm")).unwrap()
    };

    let project = Project::new();
    project.write_config(local_config());
    let animation = project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");
    let copy = project.dir.child("input/animations/prime.rbxm");
    copy.write_binary(&converted).unwrap();

    // Both write the same bytes to animations/prime.rbxm, then the sync stops
    // before it cleans the folder.
    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("are both written to animations/prime.rbxm"));

    let folder = project.dir.child("output/assets");
    folder
        .child(".asphalt-local")
        .assert(contains("\"animations/prime.rbxm\""));

    fs::remove_file(animation.path()).unwrap();
    add_models(&project);
    fs::copy(project.dir.child("input/models/tool.rbxm"), copy.path()).unwrap();

    project.run().args(["sync", "local"]).assert().success();

    assert_eq!(
        read_root(&folder.child("animations/prime.rbxm")),
        ("Model".into(), "prime".into())
    );
}

#[test]
fn local_does_not_write_through_a_link_out_of_its_folder() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "local"]).assert().success();

    let outside = project.dir.child("outside");
    let victim = outside.child("prime.rbxm");
    victim.write_str("not asphalt's").unwrap();
    let animations = project
        .dir
        .path()
        .join("output")
        .join("assets")
        .join("animations");
    fs::remove_dir_all(&animations).unwrap();
    link_dir(&animations, outside.path());
    project.add_file_at("input/animations/second.fbx", "fbx/prime.fbx");

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("is a link, so Asphalt won't write through it"));

    victim.assert("not asphalt's");
    outside
        .child("second.rbxm")
        .assert(predicate::path::missing());
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
}

// Only on Unix, as a link to a file needs a privilege on Windows
#[cfg(unix)]
#[test]
fn local_does_not_write_its_manifest_through_a_link() {
    let project = Project::new();
    project.write_config(local_config());
    project.run().args(["sync", "local"]).assert().success();

    let victim = project.dir.child("victim.json");
    victim.write_str(r#"{"files":[]} "#).unwrap();
    let manifest = project.dir.path().join("output/assets/.asphalt-local");
    fs::remove_file(&manifest).unwrap();
    std::os::unix::fs::symlink(victim.path(), &manifest).unwrap();
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("is a link, so Asphalt won't write through it"));

    victim.assert(r#"{"files":[]} "#);
}

fn content_folder(project: &Project) -> std::path::PathBuf {
    let mut folders: Vec<_> = fs::read_dir(project.content.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(folders.len(), 1, "{folders:?}");
    folders.remove(0)
}

fn content_files(project: &Project) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(content_folder(project))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name != ".asphalt-local")
        .collect();
    names.sort();
    names
}

#[test]
fn local_writes_images_to_the_content_folder() {
    let project = Project::new();
    project.write_config(local_config());
    let uploaded = project.add_file_at("input/images/icon.png", "test1.png");
    project.add_file_at("input/images/new.png", "test2.jpg");

    let mut table = toml::Table::new();
    table.insert("version".into(), 2.into());
    table.insert("inputs".into(), {
        let mut inputs = toml::Table::new();
        inputs.insert("assets".into(), {
            let mut assets = toml::Table::new();
            assets.insert(hash(&uploaded), {
                let mut entry = toml::Table::new();
                entry.insert("asset_id".into(), toml::Value::Integer(555));
                entry.into()
            });
            assets.into()
        });
        inputs.into()
    });
    project.write_lockfile(table);

    project.run().args(["sync", "local"]).assert().success();

    let folder = content_folder(&project);
    let names = content_files(&project);
    assert_eq!(names.len(), 2);
    for name in &names {
        let hash = blake3::hash(&fs::read(folder.join(name)).unwrap()).to_string();
        assert_eq!(name, &format!("{hash}.png"));
    }
    let folder_name = folder.file_name().unwrap().to_string_lossy().to_string();
    assert!(folder_name.starts_with(".asphalt-"));

    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains(format!(
            "[\"images/icon.png\"] = \"rbxasset://{folder_name}/"
        )))
        .assert(contains("is_studio").not())
        .assert(contains("rbxassetid").not())
        .assert(contains(format!(
            "[\"images/new.png\"] = \"rbxasset://{folder_name}/"
        )));
}

#[test]
fn local_deletes_stale_content_files_and_keeps_others() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/images/keep.png", "test1.png");
    let removed = project.add_file_at("input/images/gone.png", "test2.jpg");

    project.run().args(["sync", "local"]).assert().success();
    let before = content_files(&project);
    assert_eq!(before.len(), 2);

    let folder = content_folder(&project);
    fs::write(folder.join("mine.txt"), "not asphalt's").unwrap();

    fs::remove_file(removed.path()).unwrap();
    project.run().args(["sync", "local"]).assert().success();

    let after = content_files(&project);
    assert_eq!(after.len(), 2);
    assert!(after.contains(&"mine.txt".to_string()));
    let kept = after.iter().find(|name| *name != "mine.txt").unwrap();
    assert!(before.contains(kept));
    let manifest = fs::read_to_string(folder.join(".asphalt-local")).unwrap();
    assert!(manifest.contains(kept.as_str()));
    assert_eq!(manifest.matches(".png").count(), 1);
}

#[test]
fn local_does_not_write_content_through_a_link() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/images/keep.png", "test1.png");
    project.run().args(["sync", "local"]).assert().success();

    let folder = content_folder(&project);
    let outside = assert_fs::TempDir::new().unwrap();
    fs::write(outside.path().join("victim.png"), "x").unwrap();
    let manifest = fs::read_to_string(folder.join(".asphalt-local")).unwrap();
    fs::write(
        folder.join(".asphalt-local"),
        manifest.replace("\"files\": [", "\"files\": [\n    \"../victim.png\","),
    )
    .unwrap();

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("isn't the path of a file"));
    assert!(outside.path().join("victim.png").exists());
}

#[test]
fn local_writes_and_cleans_every_studio() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/images/keep.png", "test1.png");
    let removed = project.add_file_at("input/images/gone.png", "test2.jpg");
    let studios = ["old", "new"].map(|name| project.content.path().join(name));
    let sync = || {
        project
            .run()
            .env(
                "ASPHALT_CONTENT_PATH",
                std::env::join_paths(&studios).unwrap(),
            )
            .args(["sync", "local"])
            .assert()
            .success()
    };
    for studio in &studios {
        fs::create_dir(studio).unwrap();
    }

    sync();
    assert_eq!(studios.each_ref().map(|studio| pngs(studio)), [2, 2]);

    fs::remove_file(removed.path()).unwrap();
    sync();
    assert_eq!(studios.each_ref().map(|studio| pngs(studio)), [1, 1]);
}

#[test]
fn local_leaves_out_a_studio_it_cannot_write_to() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/images/icon.png", "test1.png");
    project.run().args(["sync", "local"]).assert().success();
    let name = content_folder(&project).file_name().unwrap().to_owned();

    let studios = ["blocked", "open"].map(|name| project.content.path().join(name));
    for studio in &studios {
        fs::create_dir(studio).unwrap();
    }
    fs::write(studios[0].join(&name), "a file where the folder goes").unwrap();

    project
        .run()
        .env(
            "ASPHALT_CONTENT_PATH",
            std::env::join_paths(&studios).unwrap(),
        )
        .args(["sync", "local"])
        .assert()
        .success()
        .stderr(contains("Assets won't load in the Studio that reads"));
    assert_eq!(pngs(&studios[1]), 1);
}

#[test]
fn local_watch_writes_to_a_studio_installed_later() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/images/icon.png", "test1.png");
    let studios = ["old", "new"].map(|name| project.content.path().join(name));
    fs::create_dir(&studios[0]).unwrap();

    let _child = KillOnDrop(
        std::process::Command::new(assert_cmd::cargo::cargo_bin!())
            .args(["sync", "local", "--watch"])
            .current_dir(project.dir.path())
            .env("ASPHALT_TEST", "true")
            .env(
                "ASPHALT_CONTENT_PATH",
                std::env::join_paths(&studios).unwrap(),
            )
            .env_remove("ASPHALT_API_KEY")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let wait_for_png = |studio: &std::path::Path| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while pngs(studio) != 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "Timed out waiting for {}",
                studio.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    wait_for_png(&studios[0]);

    // An update into a new version folder
    fs::create_dir(&studios[1]).unwrap();
    wait_for_png(&studios[1]);

    // An update that replaces Studio in place
    fs::remove_dir_all(&studios[1]).unwrap();
    fs::create_dir(&studios[1]).unwrap();
    wait_for_png(&studios[1]);
}

/// How many images are in the project's folder in a content folder.
fn pngs(content: &std::path::Path) -> usize {
    walkdir::WalkDir::new(content)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "png"))
        .count()
}

#[test]
fn local_warns_when_the_content_folder_is_missing() {
    let project = Project::new();
    project.write_config(local_config());
    add_models(&project);
    project.add_file_at("input/images/icon.png", "test1.png");

    project
        .run()
        .env(
            "ASPHALT_CONTENT_PATH",
            project.content.path().join("missing"),
        )
        .args(["sync", "local"])
        .assert()
        .success()
        .stderr(contains("content folder"))
        .stderr(contains("images/icon.png is left out"));

    project
        .dir
        .child("output/assets/models/hero.rbxm")
        .assert(predicate::path::exists());
    assert!(!project.content.path().join("missing").exists());
}

#[test]
fn local_refuses_to_find_the_real_content_folder_in_tests() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/images/icon.png", "test1.png");

    project
        .run()
        .env_remove("ASPHALT_CONTENT_PATH")
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("ASPHALT_CONTENT_PATH must be set in tests"));
}

#[test]
fn local_uses_the_script_for_folder_names_that_cannot_be_locals() {
    let project = Project::new();
    project.write_config(local_config());
    project
        .dir
        .child("input/end/one.rbxmx")
        .write_str(MODEL_XML)
        .unwrap();
    project
        .dir
        .child("input/assets/two.rbxmx")
        .write_str(MODEL_XML)
        .unwrap();
    project.add_file_at("input/animations/three.fbx", "fbx/prime.fbx");
    project.run().args(["sync", "local"]).assert().success();
    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("= script[\"end\"].one :: "))
        .assert(contains("= script.assets.two :: "))
        .assert(contains("= animations.three :: "))
        .assert(contains("local animations = script.animations\n"))
        .assert(contains("local assets = script").not())
        .assert(contains("local end").not());
}

fn read_model(path: &ChildPath) -> rbx_dom_weak::WeakDom {
    rbx_binary::from_reader(fs::read(path).unwrap().as_slice()).unwrap()
}

fn instances_of<'a>(
    dom: &'a rbx_dom_weak::WeakDom,
    class: &'a str,
) -> impl Iterator<Item = &'a rbx_dom_weak::Instance> {
    dom.descendants()
        .filter(move |instance| instance.class == class)
}

fn mesh_uri(part: &rbx_dom_weak::Instance) -> String {
    match part.properties.get(&"MeshContent".into()) {
        Some(rbx_dom_weak::types::Variant::Content(content)) => {
            content.as_uri().unwrap().to_string()
        }
        other => panic!("{} has no MeshContent: {other:?}", part.name),
    }
}

#[test]
fn local_builds_a_model_from_an_fbx() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project.run().args(["sync", "local"]).assert().success();

    let folder = project.dir.child("output/assets");
    assert_eq!(
        read_root(&folder.child("animations/prime.rbxm")),
        ("KeyframeSequence".into(), "prime".into())
    );
    let model_file = folder.child("models/watch.rbxm");
    assert_eq!(read_root(&model_file), ("Model".into(), "watch".into()));

    let content = content_folder(&project);
    let content_name = content.file_name().unwrap().to_string_lossy().to_string();
    let meshes = content_files(&project);
    assert!(!meshes.is_empty());
    for name in &meshes {
        let hash = blake3::hash(&fs::read(content.join(name)).unwrap()).to_string();
        assert_eq!(name, &format!("{hash}.mesh"));
    }

    let dom = read_model(&model_file);
    let parts: Vec<_> = instances_of(&dom, "MeshPart").collect();
    assert!(!parts.is_empty());
    for part in &parts {
        let uri = mesh_uri(part);
        let file = uri
            .strip_prefix(&format!("rbxasset://{content_name}/"))
            .unwrap_or_else(|| panic!("{} reads {uri}", part.name));
        assert!(meshes.contains(&file.to_string()), "{file} wasn't written");
    }

    let motors: Vec<_> = instances_of(&dom, "Motor6D").collect();
    assert!(!motors.is_empty(), "The model has no joints");
    for motor in motors {
        for property in ["Part0", "Part1"] {
            let Some(rbx_dom_weak::types::Variant::Ref(part)) =
                motor.properties.get(&property.into())
            else {
                panic!("{} has no {property}", motor.name);
            };
            assert_eq!(dom.get_by_ref(*part).unwrap().class, "MeshPart");
        }
    }

    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("[\"models/watch.fbx\"] = models.watch :: Model,"))
        .assert(contains(
            "[\"animations/prime.fbx\"] = animations.prime :: KeyframeSequence,",
        ));
}

#[test]
fn local_deletes_the_meshes_of_a_removed_model() {
    let project = Project::new();
    project.write_config(local_config());
    let model = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
    project.add_file_at("input/images/keep.png", "test1.png");

    project.run().args(["sync", "local"]).assert().success();
    let before = content_files(&project);
    assert!(before.iter().any(|name| name.ends_with(".mesh")));

    fs::remove_file(model.path()).unwrap();
    project.run().args(["sync", "local"]).assert().success();

    let after = content_files(&project);
    assert_eq!(after.len(), 1);
    assert!(after[0].ends_with(".png"));
    let manifest = fs::read_to_string(content_folder(&project).join(".asphalt-local")).unwrap();
    assert!(!manifest.contains(".mesh"));
    project
        .dir
        .child("output/assets/models")
        .assert(predicate::path::missing());
}

#[test]
fn local_leaves_an_unchanged_model_alone() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");

    project.run().args(["sync", "local"]).assert().success();
    let path = project.dir.child("output/assets/models/watch.rbxm");
    let before = fs::read(path.path()).unwrap();
    let modified = || fs::metadata(path.path()).unwrap().modified().unwrap();
    let first = modified();

    std::thread::sleep(std::time::Duration::from_millis(50));
    project.run().args(["sync", "local"]).assert().success();

    assert_eq!(first, modified(), "A second run rewrote the model");
    assert!(before == fs::read(path.path()).unwrap());
}

#[test]
fn local_warns_of_an_fbx_it_cannot_build() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/models/clip.fbx", "fbx/prime.fbx");

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .success()
        .stderr(contains("models/clip.fbx isn't built as a model"))
        .stderr(contains("fbx_animations"));

    project
        .dir
        .child("output/assets/models/clip.rbxm")
        .assert(predicate::path::missing());
}

#[test]
fn local_without_the_content_folder_leaves_a_model_out() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");

    project
        .run()
        .env(
            "ASPHALT_CONTENT_PATH",
            project.content.path().join("missing"),
        )
        .args(["sync", "local"])
        .assert()
        .success()
        .stderr(contains("models/watch.fbx is left out"));

    project
        .dir
        .child("output/assets/models/watch.rbxm")
        .assert(predicate::path::missing());
}

fn lockfile_entry(project: &Project, source: &ChildPath) -> toml::Value {
    let lockfile: toml::Table =
        toml::from_str(&fs::read_to_string(project.dir.child("asphalt.lock.toml")).unwrap())
            .unwrap();
    lockfile["inputs"]["assets"][&hash(source)].clone()
}

fn vector3(part: &rbx_dom_weak::Instance, property: &str) -> [f32; 3] {
    match part.properties.get(&property.into()) {
        Some(rbx_dom_weak::types::Variant::Vector3(value)) => [value.x, value.y, value.z],
        other => panic!("{} has no {property}: {other:?}", part.name),
    }
}

#[test]
fn cloud_builds_a_model_with_the_meshes_roblox_made() {
    let project = Project::new();
    project.write_config(local_config());
    let source = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    cloud_sync(&project)
        .success()
        .stderr(contains("Downloading what Roblox made of models/watch.fbx"));

    project
        .dir
        .child("output/assets.luau")
        .assert(predicate::path::missing());
    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("[\"models/watch.fbx\"] = models.watch :: Model,"))
        .assert(contains("[\"animations/prime.fbx\"] = \"rbxassetid://"));
    project
        .dir
        .child("output/assets/animations")
        .assert(predicate::path::missing());

    let model_file = project.dir.child("output/assets/models/watch.rbxm");
    assert_eq!(read_root(&model_file), ("Model".into(), "watch".into()));
    let dom = read_model(&model_file);
    let parts: Vec<_> = instances_of(&dom, "MeshPart").collect();
    assert!(!parts.is_empty());
    assert!(instances_of(&dom, "Motor6D").next().is_some());

    let entry = lockfile_entry(&project, &source);
    let cached = entry["parts"].as_table().unwrap();
    assert_eq!(cached.len(), parts.len());
    for part in parts {
        let uri = mesh_uri(part);
        assert!(
            uri.starts_with("rbxassetid://"),
            "{} reads {uri}",
            part.name
        );
        let size = vector3(part, "Size");
        let initial_size = vector3(part, "InitialSize");
        for axis in 0..3 {
            assert!((initial_size[axis] - size[axis] * 100.0).abs() < 1e-3);
        }
        assert_eq!(cached[&part.name]["mesh_id"].as_str(), Some(uri.as_str()));
    }
}

#[test]
fn cloud_reads_what_roblox_made_from_the_lockfile() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");

    cloud_sync(&project)
        .success()
        .stderr(contains("Downloading"));
    let first = fs::read(project.dir.child("output/assets/models/watch.rbxm")).unwrap();

    cloud_sync(&project)
        .success()
        .stderr(contains("Downloading").not());
    let second = fs::read(project.dir.child("output/assets/models/watch.rbxm")).unwrap();
    assert!(first == second);
}

#[test]
fn local_without_the_content_folder_uses_the_meshes_roblox_made() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");

    cloud_sync(&project).success();
    let cloud = fs::read(project.dir.child("output/assets/models/watch.rbxm")).unwrap();

    project
        .run()
        .env(
            "ASPHALT_CONTENT_PATH",
            project.content.path().join("missing"),
        )
        .args(["sync", "local"])
        .assert()
        .success();
    let local = fs::read(project.dir.child("output/assets/models/watch.rbxm")).unwrap();
    assert!(cloud == local);

    project.run().args(["sync", "local"]).assert().success();
    let dom = read_model(&project.dir.child("output/assets/models/watch.rbxm"));
    for part in instances_of(&dom, "MeshPart") {
        assert!(mesh_uri(part).starts_with("rbxasset://.asphalt-"));
    }
}

#[test]
fn cloud_deletes_the_folder_module_of_a_removed_model() {
    let project = Project::new();
    project.write_config(local_config());
    let model = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
    project.add_file_at("input/images/icon.png", "test1.png");

    cloud_sync(&project).success();
    project
        .dir
        .child("output/assets/models/watch.rbxm")
        .assert(predicate::path::exists());

    fs::remove_file(model.path()).unwrap();
    cloud_sync(&project).success();

    project
        .dir
        .child("output/assets")
        .assert(predicate::path::missing());
    project
        .dir
        .child("output/assets.luau")
        .assert(contains("[\"images/icon.png\"] = \"rbxassetid://"));
}

#[test]
fn dry_run_lists_models_without_downloading() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .failure()
        .stderr(contains(
            "Dry run: model models/watch.fbx would be uploaded",
        ))
        .stderr(contains("Downloading").not());

    cloud_sync(&project).success();

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .success()
        .stderr(contains("Dry run: model models/watch.fbx is uploaded as"))
        .stderr(contains(
            "with what Roblox made of its parts in the lockfile",
        ))
        .stderr(contains("Downloading").not());
}

#[test]
fn cloud_keeps_the_upload_of_a_model_it_could_not_write() {
    let project = Project::new();
    let mut config = local_config();
    config["inputs"]["assets"]
        .as_table_mut()
        .unwrap()
        .insert("output_basename".into(), "init".into());
    project.write_config(config);
    let source = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");

    cloud_sync(&project)
        .failure()
        .stderr(contains("but its model couldn't be built"))
        .stderr(contains("the output_basename can't be init"));

    let entry = lockfile_entry(&project, &source);
    assert_eq!(
        entry["asset_id"].as_integer(),
        Some(hash_as_asset_id(&source))
    );
}

#[test]
fn cloud_does_not_write_through_a_folder_module_that_is_a_link_after_a_failure() {
    let project = Project::new();
    project.write_config(local_config());
    project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
    project.add_file_at("input/images/icon.png", "test1.png");

    let outside = project.dir.child("outside");
    outside
        .child(".asphalt-local")
        .write_str(r#"{"files":[]}"#)
        .unwrap();
    let victim = outside.child("init.luau");
    let original = "-- This file is automatically @generated by Asphalt.\nreturn 1";
    victim.write_str(original).unwrap();
    fs::create_dir_all(project.dir.path().join("output")).unwrap();
    link_dir(
        &project.dir.path().join("output").join("assets"),
        outside.path(),
    );

    cloud_sync(&project)
        .failure()
        .stderr(contains("is a link, so Asphalt won't write through it"));

    victim.assert(original);
    outside.child("models").assert(predicate::path::missing());
}

#[test]
fn cloud_uploads_and_downloads_a_duplicate_model_once() {
    let project = Project::new();
    project.write_config(local_config());
    let source = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
    project.add_file_at("input/models/spare.fbx", "fbx/rigged_watch.fbx");

    let output = project
        .run()
        .args(["sync", "--api-key", "test", "-v"])
        .assert()
        .success()
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8_lossy(&output);
    assert_eq!(stderr.matches("Uploading models/").count(), 1, "{stderr}");
    assert_eq!(
        stderr.matches("Downloading what Roblox made").count(),
        1,
        "{stderr}"
    );

    for name in ["watch", "spare"] {
        assert_eq!(
            read_root(
                &project
                    .dir
                    .child(format!("output/assets/models/{name}.rbxm"))
            ),
            ("Model".into(), name.into())
        );
    }
    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("[\"models/watch.fbx\"] = models.watch :: Model,"))
        .assert(contains("[\"models/spare.fbx\"] = models.spare :: Model,"));
    assert!(lockfile_entry(&project, &source)["parts"].is_table());
}

/// Edits the watch's entry in the lockfile.
fn edit_lockfile_entry(project: &Project, source: &ChildPath, edit: impl Fn(&mut toml::Table)) {
    let path = project.dir.child("asphalt.lock.toml");
    let mut lockfile: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    edit(
        lockfile["inputs"]["assets"][&hash(source)]
            .as_table_mut()
            .unwrap(),
    );
    project.write_lockfile(lockfile);
}

/// Makes the entry one of an Asphalt that uploaded the FBX as it was, as asset
/// 1. Its parts are left the right size, as those of cubes would be.
fn make_old(entry: &mut toml::Table) {
    entry.remove("rewrite").unwrap();
    entry["asset_id"] = 1.into();
    for (_, part) in entry["parts"].as_table_mut().unwrap() {
        part["mesh_id"] = "rbxassetid://2".into();
    }
}

/// Swaps the Y and Z of the entry's parts.
fn make_sideways(entry: &mut toml::Table) {
    for (_, part) in entry["parts"].as_table_mut().unwrap() {
        part["initial_size"].as_array_mut().unwrap().swap(1, 2);
    }
}

fn verbose_cloud_sync(project: &Project) -> assert_cmd::assert::Assert {
    project
        .run()
        .args(["sync", "--api-key", "test", "-v"])
        .assert()
}

#[test]
fn cloud_uploads_a_model_of_an_older_asphalt_again() {
    let edits: [fn(&mut toml::Table); 4] = [
        make_old,
        |entry| {
            make_old(entry);
            entry.insert("rewrite".into(), 1.into());
        },
        |entry| {
            make_old(entry);
            make_sideways(entry);
        },
        |entry| {
            make_old(entry);
            entry.remove("parts");
        },
    ];
    for edit in edits {
        let project = Project::new();
        project.write_config(local_config());
        let source = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
        cloud_sync(&project).success();
        let good = lockfile_entry(&project, &source);

        edit_lockfile_entry(&project, &source, edit);
        project
            .run()
            .args(["sync", "cloud", "--dry-run"])
            .assert()
            .failure()
            .stderr(contains(
                "Dry run: model models/watch.fbx would be uploaded again",
            ))
            .stderr(contains("1 new assets would be synced"));

        verbose_cloud_sync(&project)
            .success()
            .stderr(contains("Uploading models/watch.fbx").count(1));
        assert_eq!(lockfile_entry(&project, &source), good);

        verbose_cloud_sync(&project)
            .success()
            .stderr(contains("Uploading").not())
            .stderr(contains("Downloading").not());
        assert_eq!(lockfile_entry(&project, &source), good);
    }
}

#[test]
fn cloud_downloads_a_current_model_without_parts_and_does_not_upload_it() {
    let project = Project::new();
    project.write_config(local_config());
    let source = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
    cloud_sync(&project).success();
    let good = lockfile_entry(&project, &source);
    edit_lockfile_entry(&project, &source, |entry| {
        entry.remove("parts").unwrap();
    });

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .success()
        .stderr(contains("what Roblox made of it would be downloaded"));
    verbose_cloud_sync(&project)
        .success()
        .stderr(contains("Downloading what Roblox made of models/watch.fbx").count(1))
        .stderr(contains("Uploading").not());
    assert_eq!(lockfile_entry(&project, &source), good);
}

#[test]
fn cloud_uploads_a_model_that_comes_out_sideways_once() {
    let project = Project::new();
    project.write_config(local_config());
    let source = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
    let sync = || {
        project
            .run()
            .env("ASPHALT_TEST", "sideways")
            .args(["sync", "--api-key", "test", "-v"])
            .assert()
            .failure()
            .stderr(contains("aren't the shape of their parts"))
            .stderr(contains("WristDeviceStrap"))
    };

    sync().stderr(contains("Uploading models/watch.fbx").count(1));
    let entry = lockfile_entry(&project, &source);

    for _ in 0..2 {
        sync()
            .stderr(contains("Uploading").not())
            .stderr(contains("Downloading").not());
        assert_eq!(lockfile_entry(&project, &source), entry);
    }

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .failure()
        .stderr(contains("aren't the shape of their parts"))
        .stderr(contains("Dry run: model").not());
    project
        .dir
        .child("output/assets/models/watch.rbxm")
        .assert(predicate::path::missing());
}

#[test]
fn local_without_the_content_folder_leaves_out_a_model_with_bad_meshes() {
    for edit in [make_old, make_sideways] {
        let project = Project::new();
        project.write_config(local_config());
        let source = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
        cloud_sync(&project).success();
        edit_lockfile_entry(&project, &source, edit);

        project
            .run()
            .env(
                "ASPHALT_CONTENT_PATH",
                project.content.path().join("missing"),
            )
            .args(["sync", "local"])
            .assert()
            .success()
            .stderr(contains("models/watch.fbx is left out"));
    }
}

#[test]
fn only_a_model_built_from_an_fbx_is_marked_as_rewritten() {
    let project = Project::new();
    project.write_config(local_config());
    let model = project.add_file_at("input/models/watch.fbx", "fbx/rigged_watch.fbx");
    let clip = project.add_file_at("input/models/clip.fbx", "fbx/prime.fbx");
    let image = project.add_file_at("input/images/icon.png", "test1.png");
    cloud_sync(&project).success();

    assert_eq!(
        lockfile_entry(&project, &model)["rewrite"].as_integer(),
        Some(2)
    );
    for source in [&clip, &image] {
        let entry = lockfile_entry(&project, source);
        assert_eq!(entry.as_table().unwrap().len(), 1, "{entry}");
    }
    verbose_cloud_sync(&project)
        .success()
        .stderr(contains("Uploading").not());
}

fn instance_models_config() -> toml::Table {
    toml! {
        [creator]
        type = "user"
        id = 12345

        [inputs.assets]
        path = "input/**/*"
        output_path = "output"
        fbx_animations = "input/animations/**/*.fbx"
        instance_models = "input/models/**/*.rbxm"
    }
}

fn lockfile_has(project: &Project, source: &ChildPath) -> bool {
    let lockfile: toml::Table =
        toml::from_str(&fs::read_to_string(project.dir.child("asphalt.lock.toml")).unwrap())
            .unwrap();
    lockfile["inputs"]["assets"]
        .as_table()
        .is_some_and(|assets| assets.contains_key(&hash(source)))
}

#[test]
fn instance_models_write_the_same_instance_in_local_and_cloud() {
    let project = Project::new();
    project.write_config(instance_models_config());
    add_models(&project);
    let tool = project.dir.child("input/models/tool.rbxm");
    let hero = project.dir.child("input/models/hero.rbxmx");

    project.run().args(["sync", "local"]).assert().success();
    let local = fs::read(project.dir.child("output/assets/models/tool.rbxm")).unwrap();
    fs::remove_dir_all(project.dir.child("output").path()).unwrap();

    cloud_sync(&project).success();
    let cloud_file = project.dir.child("output/assets/models/tool.rbxm");
    assert!(fs::read(cloud_file.path()).unwrap() == local);
    assert_eq!(read_root(&cloud_file), ("Model".into(), "tool".into()));

    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("[\"models/tool.rbxm\"] = models.tool :: Model,"))
        .assert(contains("[\"models/hero.rbxmx\"] = \"rbxassetid://"));
    assert!(
        !lockfile_has(&project, &tool),
        "An instance model has an entry"
    );
    assert!(
        lockfile_has(&project, &hero),
        "A model outside the glob wasn't uploaded"
    );
    project
        .dir
        .child("output/assets/models/hero.rbxm")
        .assert(predicate::path::missing());
}

#[test]
fn cloud_writes_a_folder_module_for_an_input_of_only_instance_models() {
    let project = Project::new();
    project.write_config(instance_models_config());
    add_models(&project);
    fs::remove_file(project.dir.child("input/models/hero.rbxmx").path()).unwrap();

    cloud_sync(&project).success();

    project
        .dir
        .child("output/assets.luau")
        .assert(predicate::path::missing());
    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("[\"models/tool.rbxm\"] = models.tool :: Model,"));
    project
        .dir
        .child("output/assets/models/tool.rbxm")
        .assert(predicate::path::exists());
    let lockfile = fs::read_to_string(project.dir.child("asphalt.lock.toml")).unwrap();
    assert!(!lockfile.contains(&hash(&project.dir.child("input/models/tool.rbxm"))));
}

#[test]
fn cloud_ignores_the_lockfile_entry_of_an_instance_model() {
    let project = Project::new();
    project.write_config(instance_models_config());
    add_models(&project);
    let tool = project.dir.child("input/models/tool.rbxm");
    project.write_lockfile({
        let mut table = toml::Table::new();
        table.insert("version".into(), 2.into());
        table.insert("inputs".into(), {
            let mut assets = toml::Table::new();
            assets.insert(hash(&tool), toml! { asset_id = 4321 }.into());
            let mut inputs = toml::Table::new();
            inputs.insert("assets".into(), assets.into());
            inputs.into()
        });
        table
    });

    cloud_sync(&project).success();

    project
        .dir
        .child("output/assets/init.luau")
        .assert(contains("[\"models/tool.rbxm\"] = models.tool :: Model,"))
        .assert(contains("4321").not());
    assert!(!lockfile_has(&project, &tool));
}

#[test]
fn cloud_dry_run_does_not_count_an_instance_model_as_new() {
    let project = Project::new();
    project.write_config(instance_models_config());
    add_models(&project);
    fs::remove_file(project.dir.child("input/models/hero.rbxmx").path()).unwrap();

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .success()
        .stderr(contains("is written as an instance, and not uploaded"));
    project
        .dir
        .child("output")
        .assert(predicate::path::missing());
}

#[test]
fn an_animation_matching_instance_models_is_refused() {
    let project = Project::new();
    let mut config = instance_models_config();
    config["inputs"]["assets"]["instance_models"] = "input/**/*.fbx".into();
    project.write_config(config);
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project
        .run()
        .args(["sync", "local"])
        .assert()
        .failure()
        .stderr(contains("matches instance_models"));
    cloud_sync(&project)
        .failure()
        .stderr(contains("matches instance_models"));
    let lockfile = fs::read_to_string(project.dir.child("asphalt.lock.toml")).unwrap_or_default();
    assert!(
        !lockfile.contains("asset_id"),
        "The refused animation was uploaded"
    );
}

fn copy_model(project: &Project, from: &str, to: &str) {
    let bytes = fs::read(project.dir.child(from).path()).unwrap();
    project.dir.child(to).write_binary(&bytes).unwrap();
}

#[test]
fn identical_models_outside_the_glob_are_uploaded_not_written() {
    let project = Project::new();
    project.write_config(instance_models_config());
    add_models(&project);
    copy_model(&project, "input/models/tool.rbxm", "input/other/a.rbxm");
    copy_model(&project, "input/models/tool.rbxm", "input/other/b.rbxm");

    cloud_sync(&project).success();

    let init = fs::read_to_string(project.dir.child("output/assets/init.luau").path()).unwrap();
    assert!(init.contains("[\"models/tool.rbxm\"] = models.tool :: Model,"));
    for name in ["other/a.rbxm", "other/b.rbxm"] {
        assert!(
            init.contains(&format!("[\"{name}\"] = \"rbxassetid://")),
            "{name} isn't its uploaded id"
        );
    }
    project
        .dir
        .child("output/assets/other")
        .assert(predicate::path::missing());
    assert!(lockfile_has(
        &project,
        &project.dir.child("input/models/tool.rbxm")
    ));
}

#[test]
fn many_identical_models_outside_the_glob_are_uploaded_not_written() {
    let project = Project::new();
    project.write_config(instance_models_config());
    add_models(&project);
    for index in 0..300 {
        copy_model(
            &project,
            "input/models/tool.rbxm",
            &format!("input/b/{index}.rbxm"),
        );
        copy_model(
            &project,
            "input/models/tool.rbxm",
            &format!("input/z/{index}.rbxm"),
        );
    }

    cloud_sync(&project).success();

    let init = fs::read_to_string(project.dir.child("output/assets/init.luau").path()).unwrap();
    assert!(init.contains("[\"z/299.rbxm\"] = \"rbxassetid://"));
    assert!(init.contains("[\"b/0.rbxm\"] = \"rbxassetid://"));
}

#[test]
fn cloud_dry_run_fails_when_a_file_is_refused() {
    let project = Project::new();
    let mut config = instance_models_config();
    config["inputs"]["assets"]["instance_models"] = "input/**/*.fbx".into();
    project.write_config(config);
    project.add_file_at("input/animations/prime.fbx", "fbx/prime.fbx");

    project
        .run()
        .args(["sync", "cloud", "--dry-run"])
        .assert()
        .failure()
        .stderr(contains("matches instance_models"));
}
