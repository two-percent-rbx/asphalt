use crate::{
    asset::{Asset, AssetRef, LocalInstance},
    config::Config,
    lockfile::LockfileEntry,
};
use anyhow::{Context, bail};
use bytes::Bytes;
use fs_err::tokio as fs;
use log::{debug, info, warn};
use relative_path::{RelativePath, RelativePathBuf};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

/// Lists the files Asphalt wrote to a local folder, which are the only ones
/// it overwrites or deletes there. It has no extension, so Rojo doesn't sync
/// it into the game.
pub const MANIFEST_NAME: &str = ".asphalt-local";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Manifest {
    files: BTreeSet<RelativePathBuf>,
}

/// Writes each input's animations and models as `.rbxm` files to the input's
/// local folder. Other assets keep the ids in the lockfile.
pub struct Local {
    folders: HashMap<String, LocalFolder>,
}

struct LocalFolder {
    path: PathBuf,
    /// The files the manifest listed when the sync started
    owned: BTreeSet<RelativePathBuf>,
}

impl Local {
    pub async fn new(config: &Config) -> anyhow::Result<Self> {
        let inputs: Vec<InputPaths> = config
            .inputs
            .iter()
            .map(|(name, input)| InputPaths {
                name,
                prefix: input.include.get_prefix(),
                output_path: &input.output_path,
                local_path: input.local_path(name),
            })
            .collect();
        check_local_paths(&inputs)?;

        let mut folders = HashMap::new();
        for input in &inputs {
            let path = config.project_dir.join(&input.local_path);
            info!(
                "Input {} writes its instances to: {}",
                input.name,
                path.display()
            );
            let owned = claim_folder(&path)
                .await
                .with_context(|| format!("Can't use the local_path of input {}", input.name))?;
            folders.insert(input.name.to_string(), LocalFolder { path, owned });
        }

        Ok(Self { folders })
    }

    pub async fn sync(
        &self,
        input_name: &str,
        asset: &Asset,
        lockfile_entry: Option<&LockfileEntry>,
    ) -> anyhow::Result<Option<AssetRef>> {
        if !asset.is_instance() {
            if lockfile_entry.is_none() {
                warn!(
                    "{} is left out of the generated code: it can't be an instance and hasn't been uploaded",
                    asset.path
                );
            }
            return Ok(lockfile_entry.map(Into::into));
        }

        let folder = self
            .folders
            .get(input_name)
            .context("Failed to find the input's local folder")?;

        let name = asset
            .path
            .file_stem()
            .context("File has no name")?
            .to_string();
        let data = asset.data.clone();
        let is_xml = asset.ext == "rbxmx";
        let (data, type_name) =
            tokio::task::spawn_blocking(move || instance_file(&data, is_xml, &name)).await??;

        let path = asset.path.with_extension("rbxm");
        let target = path.to_logical_path(&folder.path);

        if !folder.owned.contains(&path)
            && let Ok(existing) = fs::read(&target).await
            && existing != data
        {
            bail!(
                "{} is in the way: Asphalt didn't write it, so it won't overwrite it",
                target.display()
            );
        }

        write_if_changed(&target, &data).await?;

        Ok(Some(AssetRef::Local(LocalInstance { path, type_name })))
    }
}

struct InputPaths<'a> {
    name: &'a str,
    prefix: PathBuf,
    output_path: &'a Path,
    local_path: PathBuf,
}

/// Each local folder must hold only what Asphalt writes there, and nothing it
/// writes there may be read as an input. Paths are compared ignoring case, as
/// Windows and macOS do.
fn check_local_paths(inputs: &[InputPaths]) -> anyhow::Result<()> {
    for input in inputs {
        let name = input.name;
        let context = || format!("Bad local_path for input {name}");

        if input.local_path.is_absolute() {
            bail!(
                "{}: it must be relative to the project directory",
                context()
            );
        }
        let local_path = folded(&input.local_path).with_context(context)?;
        if local_path.as_str().is_empty() {
            bail!("{}: it can't be the project directory", context());
        }

        for other in inputs {
            let other_name = other.name;

            if folded(other.output_path)?.starts_with(&local_path) {
                bail!(
                    "{}: it can't be the output_path of input {other_name}, or hold it",
                    context()
                );
            }

            let prefix = folded(&other.prefix)?;
            if prefix.starts_with(&local_path) || local_path.starts_with(&prefix) {
                bail!(
                    "{}: it can't overlap the path of input {other_name}",
                    context()
                );
            }

            if other.name == name {
                continue;
            }
            let other_local_path = folded(&other.local_path)?;
            if other_local_path.starts_with(&local_path)
                || local_path.starts_with(&other_local_path)
            {
                bail!(
                    "{}: it can't overlap the local_path of input {other_name}",
                    context()
                );
            }
        }
    }

    Ok(())
}

pub fn normalize(path: &Path) -> anyhow::Result<RelativePathBuf> {
    let path = RelativePathBuf::from_path(path)
        .with_context(|| format!("{} isn't a relative path", path.display()))?
        .normalize();
    if path.as_str() == ".." || path.as_str().starts_with("../") {
        bail!("{path} is outside the project directory");
    }
    Ok(path)
}

fn folded(path: &Path) -> anyhow::Result<RelativePathBuf> {
    Ok(RelativePathBuf::from(
        normalize(path)?.as_str().to_lowercase(),
    ))
}

/// The files a local folder's manifest lists. A folder without a manifest is
/// claimed with an empty one, unless it already holds models Asphalt can't
/// tell from the user's.
async fn claim_folder(folder: &Path) -> anyhow::Result<BTreeSet<RelativePathBuf>> {
    let manifest_path = folder.join(MANIFEST_NAME);
    if manifest_path.exists() {
        let manifest: Manifest = serde_json::from_slice(&fs::read(&manifest_path).await?)
            .with_context(|| format!("Failed to read {}", manifest_path.display()))?;
        return Ok(manifest.files);
    }

    let has_models = folder.exists()
        && WalkDir::new(folder).into_iter().any(|entry| {
            entry.is_ok_and(|entry| {
                entry.file_type().is_file()
                    && entry.path().extension().is_some_and(|ext| ext == "rbxm")
            })
        });
    if has_models {
        bail!(
            "{} holds .rbxm files but no {MANIFEST_NAME}, so Asphalt can't tell its own files from others. Empty it, or choose another local_path",
            folder.display()
        );
    }

    write_manifest(folder, &Manifest::default()).await?;
    Ok(BTreeSet::new())
}

async fn write_manifest(folder: &Path, manifest: &Manifest) -> anyhow::Result<()> {
    let mut json = serde_json::to_string_pretty(manifest)?;
    json.push('\n');
    write_if_changed(&folder.join(MANIFEST_NAME), json.as_bytes()).await
}

/// The asset as a binary model file whose one root instance is named `name`,
/// so Rojo serves it under the same name.
fn instance_file(data: &Bytes, is_xml: bool, name: &str) -> anyhow::Result<(Bytes, &'static str)> {
    let mut dom = if is_xml {
        rbx_xml::from_reader(
            data.as_ref(),
            rbx_xml::DecodeOptions::new()
                .property_behavior(rbx_xml::DecodePropertyBehavior::ReadUnknown),
        )?
    } else {
        rbx_binary::from_reader(data.as_ref())?
    };

    let roots = dom.root().children().to_vec();
    let [root] = roots[..] else {
        bail!(
            "A model needs one root instance to be synced locally, but this one has {}",
            roots.len()
        );
    };

    let instance = dom
        .get_by_ref_mut(root)
        .context("Failed to get the root instance")?;
    let type_name = type_name(&instance.class);

    if !is_xml && instance.name == name {
        return Ok((data.clone(), type_name));
    }

    instance.name = name.to_string();

    let mut writer = Vec::new();
    rbx_binary::to_writer(&mut writer, &dom, &[root])?;
    Ok((writer.into(), type_name))
}

fn type_name(class: &str) -> &'static str {
    match class {
        "KeyframeSequence" => "KeyframeSequence",
        "CurveAnimation" => "CurveAnimation",
        "Model" => "Model",
        "Folder" => "Folder",
        _ => "Instance",
    }
}

/// Rojo resends a file whenever it's written, so one that hasn't changed is left alone.
pub async fn write_if_changed(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    if let Ok(existing) = fs::read(path).await
        && existing == data
    {
        debug!("Unchanged: {}", path.display());
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .await
            .context("Failed to create parent directories")?;
    }

    fs::write(path, data)
        .await
        .with_context(|| format!("Failed to write {}", path.display()))?;

    Ok(())
}

/// Deletes the files the manifest lists that aren't in `expected`, and the
/// directories that leaves empty, then lists `expected` in the manifest.
/// With `should_keep_stale`, stale files are kept and stay listed.
pub async fn clean(
    folder: &Path,
    expected: &HashSet<RelativePathBuf>,
    should_keep_stale: bool,
) -> anyhow::Result<()> {
    let manifest_path = folder.join(MANIFEST_NAME);
    let listed = match fs::read(&manifest_path).await {
        Ok(data) => {
            serde_json::from_slice::<Manifest>(&data)
                .with_context(|| format!("Failed to read {}", manifest_path.display()))?
                .files
        }
        Err(_) => BTreeSet::new(),
    };

    let mut manifest = Manifest {
        files: expected.iter().cloned().collect(),
    };

    for stale in listed.iter().filter(|path| !expected.contains(*path)) {
        if should_keep_stale {
            manifest.files.insert(stale.clone());
            continue;
        }

        let path = stale.to_logical_path(folder);
        if path.exists() {
            info!("Deleting stale instance: {}", path.display());
            fs::remove_file(&path).await?;
        }
        remove_empty_parents(folder, stale).await?;
    }

    write_manifest(folder, &manifest).await
}

async fn remove_empty_parents(folder: &Path, path: &RelativePath) -> anyhow::Result<()> {
    let mut parent = path.parent();
    while let Some(dir) = parent.filter(|dir| !dir.as_str().is_empty()) {
        let dir_path = dir.to_logical_path(folder);
        let is_empty = match fs::read_dir(&dir_path).await {
            Ok(mut entries) => entries.next_entry().await?.is_none(),
            Err(_) => false,
        };
        if !is_empty {
            break;
        }
        fs::remove_dir(&dir_path).await?;
        parent = dir.parent();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{InputPaths, check_local_paths};
    use std::path::{Path, PathBuf};

    fn input<'a>(name: &'a str, prefix: &str, local_path: &str) -> InputPaths<'a> {
        InputPaths {
            name,
            prefix: PathBuf::from(prefix),
            output_path: Path::new("src/shared"),
            local_path: PathBuf::from(local_path),
        }
    }

    fn check(local_path: &str) -> anyhow::Result<()> {
        check_local_paths(&[input("assets", "assets", local_path)])
    }

    #[test]
    fn local_path_beside_the_output() {
        assert!(check("src/shared/assets_local").is_ok());
        assert!(check("src/local").is_ok());
    }

    #[test]
    fn local_path_must_hold_only_its_own_files() {
        assert!(check(".").is_err());
        assert!(check("src").is_err());
        assert!(check("src/shared").is_err());
        assert!(check("assets").is_err());
        assert!(check("assets/local").is_err());
        assert!(check("Assets/local").is_err());
        assert!(check("../elsewhere").is_err());
        assert!(check("src/../../elsewhere").is_err());
    }

    #[test]
    fn local_path_cannot_overlap_another_input() {
        let check_pair = |local_path: &str, other_prefix: &str, other_local_path: &str| {
            check_local_paths(&[
                input("a", "assets", local_path),
                input("b", other_prefix, other_local_path),
            ])
        };

        assert!(check_pair("src/shared/a_local", "models", "src/shared/b_local").is_ok());
        assert!(check_pair("models/generated", "models", "src/shared/b_local").is_err());
        assert!(check_pair("src/shared/local", "models", "src/shared/local").is_err());
        assert!(check_pair("src/shared/local", "models", "src/shared/local/b").is_err());
        assert!(check_pair("src/shared/Local", "models", "src/shared/local").is_err());
    }
}
