use super::content::ContentFolder;
use crate::{
    asset::{Asset, AssetRef, LocalInstance},
    config::Config,
    lockfile::{Lockfile, LockfileEntry},
    model,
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
    sync::Arc,
};
use tokio::sync::Mutex;
use walkdir::WalkDir;

/// Lists the files Asphalt wrote to a local folder, which are the only ones
/// it overwrites or deletes there. It has no extension, so Rojo doesn't sync
/// it into the game.
pub const MANIFEST_NAME: &str = ".asphalt-local";

/// What a folder's manifest lists: instance files in a local folder, or any
/// file in a content folder.
#[derive(Clone, Copy)]
pub enum FileKind {
    Instance,
    Content,
}

#[derive(Serialize)]
struct Manifest<'a> {
    files: &'a BTreeSet<RelativePathBuf>,
}

#[derive(Deserialize)]
struct RawManifest {
    files: Vec<String>,
}

/// Writes each input's animations and models as `.rbxm` files to the input's
/// folder module, and every other asset to Studio's content folder when it's
/// found. Without it, those keep the ids in the lockfile. An FBX model is
/// read with rbx-fbx, its new files written to the content folder.
pub struct Local {
    folders: InstanceFolders,
    content: Option<Arc<ContentFolder>>,
}

impl Local {
    pub async fn new(config: &Config, content: Option<Arc<ContentFolder>>) -> anyhow::Result<Self> {
        let folders = InstanceFolders::new(config)?;
        for input_name in config.inputs.keys() {
            folders.claim(input_name).await?;
        }
        Ok(Self { folders, content })
    }

    pub async fn sync(
        &self,
        input_name: &str,
        asset: &Asset,
        lockfile_entry: Option<&LockfileEntry>,
        lockfile: &Lockfile,
    ) -> anyhow::Result<Option<AssetRef>> {
        if asset.is_fbx_model() {
            return self
                .sync_fbx_model(input_name, asset, lockfile_entry, lockfile)
                .await;
        }

        if !asset.is_instance() {
            if let Some(content) = &self.content {
                let file = content.write(asset).await?;
                return Ok(Some(AssetRef::Content(file)));
            }
            if lockfile_entry.is_none() {
                warn!(
                    "{} is left out of the generated code: it can't be an instance, hasn't been uploaded and Studio's content folder wasn't found",
                    asset.path
                );
            }
            return Ok(lockfile_entry.map(Into::into));
        }

        Ok(Some(self.folders.write_instance(input_name, asset).await?))
    }

    /// Builds the instance tree of an FBX. Each file rbx-fbx read unchanged
    /// keeps the URI it had, and each new one is written to Studio's content
    /// folder, or else given the mesh the lockfile says Roblox made of it, or
    /// the id the lockfile has for the image.
    async fn sync_fbx_model(
        &self,
        input_name: &str,
        asset: &Asset,
        lockfile_entry: Option<&LockfileEntry>,
        lockfile: &Lockfile,
    ) -> anyhow::Result<Option<AssetRef>> {
        let mut tree = match build_model(asset).await {
            Ok(tree) => tree,
            Err(err) => {
                warn!(
                    "{} isn't built as a model, so it's {}: {err:#}. If it's an animation, add it to fbx_animations",
                    asset.path,
                    if lockfile_entry.is_some() {
                        "its uploaded id"
                    } else {
                        "left out of the generated code"
                    }
                );
                return Ok(lockfile_entry.map(Into::into));
            }
        };

        let new = model::keep_unchanged(&mut tree);
        let mut content_files = Vec::new();
        if let Some(content) = &self.content {
            for index in new {
                let file = &tree.files()[index];
                let written = content
                    .write_file(&file.bytes, model::extension(file))
                    .await?;
                let (instance, property) = (file.instance, file.property.clone());
                tree.set_content(instance, &property, &format!("rbxasset://{}", written.uri));
                content_files.push(written.file);
            }
        } else if !new.is_empty() {
            let left_out = "is left out of the generated code: Studio's content folder wasn't found for its new files";
            let (meshes, images) = match model::new_meshes(&tree, &new, &asset.data)
                .and_then(|meshes| Ok((meshes, model::new_images(&tree, &new)?)))
            {
                Ok(new_files) => new_files,
                Err(err) => {
                    warn!(
                        "{} {left_out}, and they can't take what Roblox made of them: {err:#}",
                        asset.path
                    );
                    return Ok(None);
                }
            };
            let mut ids = HashMap::new();
            for image in &images {
                match lockfile.get(input_name, &image.hash) {
                    Some(entry) => {
                        ids.insert(image.hash, entry.asset_id);
                    }
                    None => {
                        warn!(
                            "{} {left_out}, and the lockfile doesn't have the id of its image {}",
                            asset.path, image.name
                        );
                        return Ok(None);
                    }
                }
            }
            if !meshes.is_empty() {
                match lockfile_entry {
                    Some(entry)
                        if entry.is_current_model(&asset.data)
                            && model::has_every_part(&meshes, &entry.parts)
                            && model::check_shapes(&meshes, &entry.parts).is_ok() =>
                    {
                        model::apply_roblox_parts(&mut tree, &meshes, &entry.parts)?;
                    }
                    _ => {
                        warn!(
                            "{} {left_out}, and the lockfile doesn't have what Roblox made of them",
                            asset.path
                        );
                        return Ok(None);
                    }
                }
            }
            model::apply_image_ids(&mut tree, &images, &ids)?;
        }

        Ok(Some(
            self.folders
                .write_model(input_name, &asset.path, &tree, content_files)
                .await?,
        ))
    }
}

/// Builds the instance tree of an FBX asset, its root named after its file.
pub async fn build_model(asset: &Asset) -> anyhow::Result<rbx_fbx::Tree> {
    let name = asset
        .path
        .file_stem()
        .context("File has no name")?
        .to_string();
    let data = asset.data.clone();
    let beside = asset.beside.clone();
    tokio::task::spawn_blocking(move || model::build(&data, &beside, &name)).await?
}

/// The path of the instance file written for an asset in its input.
fn instance_path(asset_path: &RelativePath) -> anyhow::Result<RelativePathBuf> {
    let path = asset_path.with_extension("rbxm");
    if path.as_str().eq_ignore_ascii_case("init.rbxm") {
        bail!("{asset_path} would be written beside init.luau as init.rbxm");
    }
    Ok(path)
}

/// The folder module of each input, which instance files are written to. A
/// folder is claimed when it's first written to, or by
/// [`InstanceFolders::claim`].
pub struct InstanceFolders {
    folders: HashMap<String, LocalFolder>,
}

struct LocalFolder {
    path: PathBuf,
    /// The input's `output_path`, which holds the folder module
    output_dir: PathBuf,
    base_name: String,
    claimed: Mutex<Option<ClaimedFolder>>,
}

struct ClaimedFolder {
    canonical_path: PathBuf,
    /// The files the manifest lists, which each file is added to before it's
    /// written, so one written by a sync that stops early is still Asphalt's
    listed: BTreeSet<RelativePathBuf>,
}

impl InstanceFolders {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        let inputs: Vec<InputPaths> = config
            .inputs
            .iter()
            .map(|(name, input)| InputPaths {
                name,
                prefix: input.include.get_prefix(),
                output_path: &input.output_path,
                folder: input.module_folder(name),
            })
            .collect();
        check_local_paths(&inputs)?;

        let folders = config
            .inputs
            .iter()
            .map(|(name, input)| {
                let folder = LocalFolder {
                    path: config.project_dir.join(input.module_folder(name)),
                    output_dir: config.project_dir.join(&input.output_path),
                    base_name: input.output_basename(name).to_string(),
                    claimed: Mutex::new(None),
                };
                (name.clone(), folder)
            })
            .collect();
        Ok(Self { folders })
    }

    /// Claims the input's folder module, if it isn't yet: lists what's
    /// Asphalt's in it, and deletes the generated file of the same name.
    pub async fn claim(&self, input_name: &str) -> anyhow::Result<()> {
        let folder = self.folder(input_name)?;
        let mut claimed = folder.claimed.lock().await;
        folder.claim(input_name, &mut claimed).await
    }

    /// Writes `data` to `path` in the input's folder module, claiming it first.
    pub async fn write(
        &self,
        input_name: &str,
        path: &RelativePathBuf,
        data: &[u8],
    ) -> anyhow::Result<()> {
        let folder = self.folder(input_name)?;
        let mut claimed = folder.claimed.lock().await;
        folder.claim(input_name, &mut claimed).await?;
        let Some(claimed) = claimed.as_mut() else {
            unreachable!("the folder was just claimed");
        };
        write_listed(
            &folder.path,
            &claimed.canonical_path,
            &mut claimed.listed,
            path,
            data,
        )
        .await
    }

    /// Writes an animation or Roblox model asset, its root instance named
    /// after its file.
    pub async fn write_instance(
        &self,
        input_name: &str,
        asset: &Asset,
    ) -> anyhow::Result<AssetRef> {
        let name = asset
            .path
            .file_stem()
            .context("File has no name")?
            .to_string();
        let data = asset.data.clone();
        let is_xml = asset.ext == "rbxmx";
        let (data, type_name) =
            tokio::task::spawn_blocking(move || instance_file(&data, is_xml, &name)).await??;

        let path = instance_path(&asset.path)?;
        self.write(input_name, &path, &data).await?;

        Ok(AssetRef::Local(LocalInstance {
            path,
            type_name,
            content_files: Vec::new(),
        }))
    }

    /// Writes the tree read from the FBX at `asset_path` in the input, which
    /// reads `content_files`.
    pub async fn write_model(
        &self,
        input_name: &str,
        asset_path: &RelativePath,
        tree: &rbx_fbx::Tree,
        content_files: Vec<RelativePathBuf>,
    ) -> anyhow::Result<AssetRef> {
        let path = instance_path(asset_path)?;
        let class = match tree.roots() {
            [root] => tree.dom().get_by_ref(*root).map(|root| root.class.as_str()),
            _ => None,
        };
        let type_name = type_name(class.context("A model needs one root instance")?);
        let data = tree.to_rbxm()?;
        self.write(input_name, &path, &data).await?;
        Ok(AssetRef::Local(LocalInstance {
            path,
            type_name,
            content_files,
        }))
    }

    fn folder(&self, input_name: &str) -> anyhow::Result<&LocalFolder> {
        self.folders
            .get(input_name)
            .context("Failed to find the input's folder module")
    }
}

impl LocalFolder {
    async fn claim(
        &self,
        input_name: &str,
        claimed: &mut Option<ClaimedFolder>,
    ) -> anyhow::Result<()> {
        if claimed.is_some() {
            return Ok(());
        }
        let context = || format!("Can't use the folder module of input {input_name}");

        check_no_links(&self.output_dir, RelativePath::new(&self.base_name))
            .await
            .with_context(context)?;
        info!(
            "Input {input_name} writes its module to: {}",
            self.path.display()
        );
        let listed = claim_folder(&self.path, FileKind::Instance)
            .await
            .with_context(context)?;
        let canonical_path = fs::canonicalize(&self.path).await?;

        // Rojo would see a file and a folder module of one name as two
        // instances, so the file goes as soon as the folder exists.
        for (ext, header) in [
            ("luau", crate::sync::codegen::LUAU_HEADER),
            ("d.ts", crate::sync::codegen::TYPESCRIPT_HEADER),
        ] {
            let base_name = &self.base_name;
            if let Some(left) =
                remove_generated(&self.output_dir, &format!("{base_name}.{ext}"), header).await?
            {
                warn!(
                    "{} wasn't written by Asphalt, so it's left in place, and Rojo will see it as well as the folder module {base_name}",
                    left.display()
                );
            }
        }

        *claimed = Some(ClaimedFolder {
            canonical_path,
            listed,
        });
        Ok(())
    }
}

/// Writes `data` to `path` in the folder, listing the file in the manifest
/// first, and refusing to replace a file the manifest doesn't list.
pub async fn write_listed(
    folder: &Path,
    canonical_folder: &Path,
    listed: &mut BTreeSet<RelativePathBuf>,
    path: &RelativePathBuf,
    data: &[u8],
) -> anyhow::Result<()> {
    let target = path.to_logical_path(folder);
    check_no_links(folder, path).await?;
    if !listed.contains(path) {
        if let Ok(existing) = fs::read(&target).await
            && existing != data
        {
            bail!(
                "{} is in the way: Asphalt didn't write it, so it won't overwrite it",
                target.display()
            );
        }
        listed.insert(path.clone());
        write_manifest(folder, listed).await?;
    }
    let target = create_parent_inside(canonical_folder, &target).await?;
    write_if_changed(&target, data).await
}

struct InputPaths<'a> {
    name: &'a str,
    prefix: PathBuf,
    output_path: &'a Path,
    folder: PathBuf,
}

/// Each folder module must hold only what Asphalt writes there, and nothing it
/// writes there may be read as an input. Paths are compared ignoring case, as
/// Windows and macOS do.
fn check_local_paths(inputs: &[InputPaths]) -> anyhow::Result<()> {
    for input in inputs {
        let name = input.name;
        let context = || format!("Bad folder module for input {name}");

        if input.folder.is_absolute() {
            bail!(
                "{}: it must be relative to the project directory",
                context()
            );
        }
        let folder = folded(&input.folder).with_context(context)?;
        if folder.as_str().is_empty() {
            bail!("{}: it can't be the project directory", context());
        }
        if folder
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("init"))
        {
            bail!(
                "{}: the output_basename can't be init, as a folder named init isn't the module of its output_path",
                context()
            );
        }

        for other in inputs {
            let other_name = other.name;

            if folded(other.output_path)?.starts_with(&folder) {
                bail!(
                    "{}: it can't be the output_path of input {other_name}, or hold it",
                    context()
                );
            }

            let prefix = folded(&other.prefix)?;
            if prefix.starts_with(&folder) || folder.starts_with(&prefix) {
                bail!(
                    "{}: it can't overlap the path of input {other_name}",
                    context()
                );
            }

            if other.name == name {
                continue;
            }
            let other_folder = folded(&other.folder)?;
            if other_folder.starts_with(&folder) || folder.starts_with(&other_folder) {
                bail!(
                    "{}: it can't overlap the folder module of input {other_name}, so each input needs its own output_path and output_basename",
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
pub async fn claim_folder(
    folder: &Path,
    kind: FileKind,
) -> anyhow::Result<BTreeSet<RelativePathBuf>> {
    if let Some(files) = read_manifest(folder, kind).await? {
        return Ok(files);
    }

    let has_files = folder.exists()
        && WalkDir::new(folder).into_iter().any(|entry| {
            entry.is_ok_and(|entry| {
                entry.file_type().is_file()
                    && match kind {
                        FileKind::Instance => {
                            entry.path().extension().is_some_and(|ext| ext == "rbxm")
                        }
                        FileKind::Content => true,
                    }
            })
        });
    if has_files {
        bail!(
            "{} holds files but no {MANIFEST_NAME}, so Asphalt can't tell its own files from others. Empty it, or choose another folder",
            folder.display()
        );
    }

    let files = BTreeSet::new();
    write_manifest(folder, &files).await?;
    Ok(files)
}

/// The files a local folder's manifest lists, or `None` without a manifest.
/// A manifest with any entry that isn't a file of its kind inside the folder is
/// refused whole, as a corrupt one is.
pub async fn read_manifest(
    folder: &Path,
    kind: FileKind,
) -> anyhow::Result<Option<BTreeSet<RelativePathBuf>>> {
    let manifest_path = folder.join(MANIFEST_NAME);
    let data = match fs::read(&manifest_path).await {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    let context = || format!("Failed to read {}", manifest_path.display());
    let manifest: RawManifest = serde_json::from_slice(&data).with_context(context)?;
    let files = manifest
        .files
        .iter()
        .map(|entry| manifest_entry(entry, kind))
        .collect::<anyhow::Result<_>>()
        .with_context(context)?;
    Ok(Some(files))
}

/// A manifest entry: a plain `/`-separated path to a file in the folder,
/// which for instances is a `.rbxm` file.
fn manifest_entry(entry: &str, kind: FileKind) -> anyhow::Result<RelativePathBuf> {
    let path = RelativePath::new(entry);
    let is_plain_name = |name: &str| !name.is_empty() && !name.ends_with(['.', ' ']);
    let is_valid = !entry.contains(['\\', ':'])
        && !Path::new(entry).is_absolute()
        && entry.split('/').all(is_plain_name)
        && path.normalize() == path
        && entry != MANIFEST_NAME
        && match kind {
            FileKind::Instance => entry.ends_with(".rbxm"),
            FileKind::Content => true,
        };
    if !is_valid {
        match kind {
            FileKind::Instance => bail!("{entry:?} isn't the path of a .rbxm file in the folder"),
            FileKind::Content => bail!("{entry:?} isn't the path of a file in the folder"),
        }
    }
    Ok(path.to_relative_path_buf())
}

pub async fn write_manifest(
    folder: &Path,
    files: &BTreeSet<RelativePathBuf>,
) -> anyhow::Result<()> {
    let mut json = serde_json::to_string_pretty(&Manifest { files })?;
    json.push('\n');
    check_no_links(folder, RelativePath::new(MANIFEST_NAME)).await?;
    write_if_changed(&folder.join(MANIFEST_NAME), json.as_bytes()).await
}

/// Refuses a path in the folder that goes through a symbolic link or a
/// junction, or is one, as writing there could reach outside the folder.
pub async fn check_no_links(folder: &Path, path: &RelativePath) -> anyhow::Result<()> {
    let mut current = folder.to_path_buf();
    for name in path.iter() {
        current.push(name);
        match fs::symlink_metadata(&current).await {
            Ok(metadata) if metadata.file_type().is_symlink() => bail!(
                "{} is a link, so Asphalt won't write through it",
                current.display()
            ),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// Creates the parent directories of `target` and gives its path through
/// them once links are followed, as long as that's inside the folder.
pub async fn create_parent_inside(
    canonical_folder: &Path,
    target: &Path,
) -> anyhow::Result<PathBuf> {
    let (Some(parent), Some(file_name)) = (target.parent(), target.file_name()) else {
        bail!("{} isn't a file", target.display());
    };
    fs::create_dir_all(parent)
        .await
        .context("Failed to create parent directories")?;
    let parent = fs::canonicalize(parent).await?;
    if !parent.starts_with(canonical_folder) {
        bail!(
            "{} resolves to outside {}, so Asphalt won't write it",
            target.display(),
            canonical_folder.display()
        );
    }
    Ok(parent.join(file_name))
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
            "A model needs one root instance to be written as an instance, but this one has {}",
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
/// With `should_keep_stale`, stale files are kept and stay listed. Nothing is
/// deleted unless every stale file resolves to a path inside the folder.
pub async fn clean(
    folder: &Path,
    kind: FileKind,
    expected: &HashSet<RelativePathBuf>,
    should_keep_stale: bool,
) -> anyhow::Result<()> {
    let listed = read_manifest(folder, kind).await?.unwrap_or_default();
    let stale: Vec<&RelativePathBuf> = listed
        .iter()
        .filter(|path| !expected.contains(*path))
        .collect();

    let mut files: BTreeSet<RelativePathBuf> = expected.iter().cloned().collect();
    if should_keep_stale {
        files.extend(stale.into_iter().cloned());
        return write_manifest(folder, &files).await;
    }

    delete_files(folder, &stale).await?;
    write_manifest(folder, &files).await
}

/// Deletes the files, and the directories that leaves empty. Nothing is
/// deleted unless every file resolves to a path inside the folder.
async fn delete_files(folder: &Path, files: &[&RelativePathBuf]) -> anyhow::Result<()> {
    let canonical_folder = fs::canonicalize(folder).await?;
    let mut deletions = Vec::new();
    for path in files {
        if let Some(target) =
            resolve_inside(&canonical_folder, &path.to_logical_path(folder)).await?
        {
            deletions.push((target, *path));
        }
    }

    for (target, path) in deletions {
        info!(
            "Deleting stale file: {}",
            path.to_logical_path(folder).display()
        );
        fs::remove_file(&target).await?;
        remove_empty_parents(&canonical_folder, folder, path).await?;
    }
    Ok(())
}

/// Writes generated code to `name` in the folder module `base_name` of
/// `output_dir`. It refuses a link anywhere from `output_dir` down, and to
/// replace a file that doesn't start with `header`, as Asphalt didn't write
/// that.
pub async fn write_generated(
    output_dir: &Path,
    base_name: &str,
    name: &str,
    header: &str,
    data: &[u8],
) -> anyhow::Result<()> {
    check_no_links(output_dir, &RelativePath::new(base_name).join(name)).await?;
    let folder = output_dir.join(base_name);
    let canonical_folder = fs::canonicalize(&folder).await?;
    let target = RelativePath::new(name).to_logical_path(&folder);
    if let Ok(existing) = fs::read(&target).await
        && !existing.starts_with(header.as_bytes())
    {
        bail!(
            "{} is in the way: Asphalt didn't write it, so it won't overwrite it",
            target.display()
        );
    }
    let target = create_parent_inside(&canonical_folder, &target).await?;
    write_if_changed(&target, data).await
}

/// Deletes the file `name` in `dir` if it starts with `header`, so Asphalt
/// wrote it. Returns the path of a file that's there but isn't Asphalt's,
/// which it leaves alone.
pub async fn remove_generated(
    dir: &Path,
    name: &str,
    header: &str,
) -> anyhow::Result<Option<PathBuf>> {
    check_no_links(dir, RelativePath::new(name)).await?;
    let path = dir.join(name);
    match fs::symlink_metadata(&path).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(Some(path)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }

    if fs::read(&path).await?.starts_with(header.as_bytes()) {
        info!("Deleting stale file: {}", path.display());
        fs::remove_file(&path).await?;
        Ok(None)
    } else {
        Ok(Some(path))
    }
}

/// Deletes the folder module `name` in `dir`, as far as Asphalt wrote it: the
/// files its manifest lists, the manifest, and the generated code in it. The
/// folder goes too when that leaves it empty; otherwise it's kept, and the
/// files left in it are warned about.
pub async fn remove_folder_module(dir: &Path, name: &str) -> anyhow::Result<()> {
    check_no_links(dir, RelativePath::new(name)).await?;
    let folder = dir.join(name);
    match fs::symlink_metadata(&folder).await {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }

    let mut left = Vec::new();

    if let Some(listed) = read_manifest(&folder, FileKind::Instance).await? {
        let listed: Vec<&RelativePathBuf> = listed.iter().collect();
        delete_files(&folder, &listed).await?;
        let manifest = RelativePath::new(MANIFEST_NAME);
        check_no_links(&folder, manifest).await?;
        fs::remove_file(manifest.to_logical_path(&folder)).await?;
    }
    for (name, header) in [
        ("init.luau", crate::sync::codegen::LUAU_HEADER),
        ("index.d.ts", crate::sync::codegen::TYPESCRIPT_HEADER),
    ] {
        left.extend(remove_generated(&folder, name, header).await?);
    }

    let is_empty = fs::read_dir(&folder).await?.next_entry().await?.is_none();
    if is_empty {
        fs::remove_dir(&folder).await?;
        return Ok(());
    }

    left.extend(
        WalkDir::new(&folder)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| !entry.file_type().is_dir())
            .map(|entry| entry.into_path()),
    );
    left.sort();
    left.dedup();
    warn!(
        "{} still holds files Asphalt didn't write, so the folder is left in place and Rojo will see it as well as the generated file: {}",
        folder.display(),
        left.iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

/// The path of an existing file once links are followed, as long as it's
/// inside `canonical_folder`, or `None` when there's no file there.
async fn resolve_inside(canonical_folder: &Path, path: &Path) -> anyhow::Result<Option<PathBuf>> {
    let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) else {
        bail!("{} isn't a file", path.display());
    };
    let Ok(parent) = fs::canonicalize(parent).await else {
        return Ok(None);
    };
    if !parent.starts_with(canonical_folder) {
        bail!(
            "{} resolves to outside {}, so Asphalt won't delete it",
            path.display(),
            canonical_folder.display()
        );
    }

    let target = parent.join(file_name);
    Ok(fs::symlink_metadata(&target)
        .await
        .is_ok_and(|metadata| metadata.is_file())
        .then_some(target))
}

/// Removes the directories between `path` and the folder that are left empty,
/// never the folder itself or anything outside it.
async fn remove_empty_parents(
    canonical_folder: &Path,
    folder: &Path,
    path: &RelativePath,
) -> anyhow::Result<()> {
    let mut parent = path.parent();
    while let Some(dir) = parent.filter(|dir| !dir.as_str().is_empty()) {
        let Ok(dir_path) = fs::canonicalize(dir.to_logical_path(folder)).await else {
            break;
        };
        if dir_path == canonical_folder || !dir_path.starts_with(canonical_folder) {
            break;
        }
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
    use super::{FileKind, InputPaths, check_local_paths, manifest_entry};
    use std::path::{Path, PathBuf};

    fn input<'a>(name: &'a str, prefix: &str, folder: &str) -> InputPaths<'a> {
        InputPaths {
            name,
            prefix: PathBuf::from(prefix),
            output_path: Path::new("src/shared"),
            folder: PathBuf::from(folder),
        }
    }

    fn check(folder: &str) -> anyhow::Result<()> {
        check_local_paths(&[input("assets", "assets", folder)])
    }

    #[test]
    fn folder_beside_the_generated_code() {
        assert!(check("src/shared/assets").is_ok());
        assert!(check("src/local").is_ok());
    }

    #[test]
    fn folder_must_hold_only_its_own_files() {
        assert!(check(".").is_err());
        assert!(check("src").is_err());
        assert!(check("src/shared").is_err());
        assert!(check("assets").is_err());
        assert!(check("assets/local").is_err());
        assert!(check("Assets/local").is_err());
        assert!(check("../elsewhere").is_err());
        assert!(check("src/../../elsewhere").is_err());
        assert!(check("src/shared/init").is_err());
        assert!(check("src/shared/INIT").is_err());
    }

    #[test]
    fn folder_cannot_overlap_another_input() {
        let check_pair = |folder: &str, other_prefix: &str, other_folder: &str| {
            check_local_paths(&[
                input("a", "assets", folder),
                input("b", other_prefix, other_folder),
            ])
        };

        assert!(check_pair("src/shared/a", "models", "src/shared/b").is_ok());
        assert!(check_pair("models/generated", "models", "src/shared/b").is_err());
        assert!(check_pair("src/shared/a", "models", "src/shared/a").is_err());
        assert!(check_pair("src/shared/a", "models", "src/shared/a/b").is_err());
        assert!(check_pair("src/shared/A", "models", "src/shared/a").is_err());
    }

    #[test]
    fn manifest_lists_rbxm_files_in_the_folder() {
        assert!(manifest_entry("one.rbxm", FileKind::Instance).is_ok());
        assert!(manifest_entry("anims/one.rbxm", FileKind::Instance).is_ok());
        assert!(manifest_entry("anims/.hidden/one.rbxm", FileKind::Instance).is_ok());
    }

    #[test]
    fn manifest_refuses_paths_out_of_the_folder() {
        for entry in [
            "",
            "..",
            "../victim.rbxm",
            "../../src/server.luau",
            "..\\..\\src\\back.rbxm",
            "anims/../one.rbxm",
            "anims/../../one.rbxm",
            "./one.rbxm",
            "anims/./one.rbxm",
            "anims//one.rbxm",
            "/one.rbxm",
            "/anims/one.rbxm",
            "C:/one.rbxm",
            "C:one.rbxm",
            "anims\\one.rbxm",
            "one.rbxm/",
            "one.rbxm:stream",
            ".. /one.rbxm",
            "anims/.../one.rbxm",
            "anims/one.luau",
            "anims/one.rbxmx",
            "anims",
        ] {
            assert!(
                manifest_entry(entry, FileKind::Instance).is_err(),
                "{entry:?} was accepted"
            );
        }
    }
}
