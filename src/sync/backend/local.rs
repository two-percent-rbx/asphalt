use crate::{
    asset::{Asset, AssetRef, LocalInstance},
    config::Config,
    lockfile::LockfileEntry,
};
use anyhow::{Context, bail};
use bytes::Bytes;
use fs_err::tokio as fs;
use log::{debug, info, warn};
use relative_path::{PathExt, RelativePathBuf};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

/// Writes each input's animations and models as `.rbxm` files to the input's
/// local folder. Other assets keep the ids in the lockfile.
pub struct Local {
    folders: HashMap<String, PathBuf>,
}

impl Local {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        let mut folders = HashMap::new();

        for (input_name, input) in &config.inputs {
            let local_path = input.local_path(input_name);
            check_local_path(&local_path, &input.output_path, &input.include.get_prefix())
                .with_context(|| format!("Bad local_path for input {input_name}"))?;

            let folder = config.project_dir.join(&local_path);
            info!(
                "Input {input_name} writes its instances to: {}",
                folder.display()
            );
            folders.insert(input_name.clone(), folder);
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
        write_if_changed(&path.to_logical_path(folder), &data).await?;

        Ok(Some(AssetRef::Local(LocalInstance { path, type_name })))
    }
}

/// The local folder is cleaned of stale files, so it must hold nothing but
/// what Asphalt writes there.
fn check_local_path(
    local_path: &Path,
    output_path: &Path,
    input_prefix: &Path,
) -> anyhow::Result<()> {
    if local_path.is_absolute() {
        bail!("It must be relative to the project directory");
    }

    let local_path = normalize(local_path)?;
    if local_path.as_str().is_empty() {
        bail!("It can't be the project directory");
    }

    let output_path = normalize(output_path)?;
    if output_path.starts_with(&local_path) {
        bail!("It can't be output_path, or hold it");
    }

    let input_prefix = normalize(input_prefix)?;
    if input_prefix.starts_with(&local_path) || local_path.starts_with(&input_prefix) {
        bail!("It can't overlap the input's path");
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

/// The asset as a binary model file whose one root instance is named `name`,
/// so Rojo serves it under the same name.
fn instance_file(data: &Bytes, is_xml: bool, name: &str) -> anyhow::Result<(Bytes, &'static str)> {
    let mut dom = if is_xml {
        rbx_xml::from_reader(data.as_ref(), Default::default())?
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
        .with_context(|| format!("Failed to write instance to {}", path.display()))?;

    Ok(())
}

/// Deletes the `.rbxm` files in `folder` that aren't in `expected`, then the
/// directories that leaves empty.
pub async fn clean(folder: &Path, expected: &HashSet<RelativePathBuf>) -> anyhow::Result<()> {
    if !folder.exists() {
        return Ok(());
    }

    for entry in WalkDir::new(folder).contents_first(true) {
        let entry = entry?;
        let path = entry.path();
        if path == folder {
            continue;
        }

        if entry.file_type().is_dir() {
            if fs::read_dir(path).await?.next_entry().await?.is_none() {
                fs::remove_dir(path).await?;
            }
            continue;
        }

        if path.extension().is_none_or(|ext| ext != "rbxm") {
            continue;
        }

        if !expected.contains(&path.relative_to(folder)?) {
            info!("Deleting stale instance: {}", path.display());
            fs::remove_file(path).await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_local_path;
    use std::path::Path;

    fn check(local_path: &str) -> anyhow::Result<()> {
        check_local_path(
            Path::new(local_path),
            Path::new("src/shared"),
            Path::new("assets"),
        )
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
        assert!(check("../elsewhere").is_err());
        assert!(check("src/../../elsewhere").is_err());
    }
}
