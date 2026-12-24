use crate::{
    asset::{self, Asset},
    cli::SyncTarget,
    config::Config,
    glob::Glob,
    hash::Hash,
    lockfile::Lockfile,
    model,
    sync::{
        TargetBackend, TargetSynced,
        backend::{Uploaded, local::build_model},
    },
};
use anyhow::Context;
use fs_err::tokio as fs;
use log::{debug, info, warn};
use relative_path::PathExt;
use resvg::usvg::fontdb;
use std::{
    collections::{
        BTreeMap, HashMap, HashSet,
        hash_map::{self},
    },
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    sync::{Mutex, Semaphore, mpsc::UnboundedSender},
    task::JoinSet,
};
use walkdir::WalkDir;

pub struct Params {
    pub target: SyncTarget,
    pub existing_lockfile: Lockfile,
    pub font_db: Arc<fontdb::Database>,
    pub backend: Option<TargetBackend>,
}

struct InputState {
    params: Arc<Params>,
    input_name: String,
    input_prefix: PathBuf,
    seen_hashes: Arc<Mutex<HashMap<Hash, PathBuf>>>,
    bleed: bool,
    project_dir: PathBuf,
    fbx_animations: Option<Glob>,
    instance_models: Option<Glob>,
    beside: Arc<Beside>,
}

/// The files each FBX model names beside it, by the FBX's path, which are
/// read with it rather than synced as assets of their own.
type Beside = HashMap<PathBuf, Vec<(String, PathBuf)>>;

pub async fn walk(params: Params, config: &Config, tx: &UnboundedSender<super::Event>) {
    let params = Arc::new(params);

    let inputs: Vec<_> = config
        .inputs
        .iter()
        .map(|(input_name, input)| {
            let input_prefix = config.project_dir.join(input.include.get_prefix());
            let paths = input_files(&config.project_dir, &input_prefix, &input.include);
            (input_name, input, input_prefix, paths)
        })
        .collect();

    let mut beside = Beside::new();
    for (_, input, _, paths) in &inputs {
        for path in paths {
            let is_fbx_model = path.extension().is_some_and(|ext| ext == "fbx")
                && !matches_glob(input.fbx_animations.as_ref(), &config.project_dir, path);
            if !is_fbx_model {
                continue;
            }
            let Ok(data) = fs::read(path).await else {
                continue;
            };
            let paths = model::paths_beside(path, &data);
            if !paths.is_empty() {
                beside.insert(path.clone(), paths);
            }
        }
    }
    let claimed: HashSet<PathBuf> = beside
        .values()
        .flatten()
        .map(|(_, path)| path.clone())
        .collect();
    let beside = Arc::new(beside);

    for (input_name, input, input_prefix, paths) in inputs {
        let state = Arc::new(InputState {
            params: params.clone(),
            input_name: input_name.clone(),
            input_prefix,
            seen_hashes: Arc::new(Mutex::new(HashMap::new())),
            bleed: input.bleed,
            project_dir: config.project_dir.clone(),
            fbx_animations: input.fbx_animations.clone(),
            instance_models: input.instance_models.clone(),
            beside: beside.clone(),
        });

        let mut join_set = JoinSet::new();
        let semaphore = Arc::new(Semaphore::new(50));

        for path in paths {
            if claimed.contains(&path) {
                debug!(
                    "{} is read with the FBX that names it beside it",
                    path.display()
                );
                continue;
            }

            let state = state.clone();
            let semaphore = semaphore.clone();
            let tx = tx.clone();

            tx.send(super::Event::Discovered(path.clone())).unwrap();

            join_set.spawn(async move {
                let _permit = semaphore.acquire_owned().await.unwrap();

                tx.send(super::Event::InFlight(path.clone())).unwrap();

                if let Err(e) = process_entry(state.clone(), &path, &tx).await {
                    warn!("Failed to process file {}: {e:?}", path.display());
                    let uploaded = e
                        .downcast_ref::<Uploaded>()
                        .into_iter()
                        .flat_map(|uploaded| &uploaded.entries)
                        .map(|(hash, entry)| (state.input_name.clone(), *hash, entry.clone()))
                        .collect();
                    tx.send(super::Event::Failed {
                        path: path.clone(),
                        uploaded,
                    })
                    .unwrap();
                }
            });
        }

        while join_set.join_next().await.is_some() {}
    }
}

/// The files of an input that are assets of a supported type.
fn input_files(project_dir: &Path, input_prefix: &Path, include: &Glob) -> Vec<PathBuf> {
    WalkDir::new(input_prefix)
        .into_iter()
        .filter_entry(|entry| {
            let path = entry.path();
            if path == input_prefix {
                return true;
            }
            if entry.file_type().is_dir() {
                return true;
            }
            if let Ok(rel_path) = path.strip_prefix(project_dir) {
                include.is_match(rel_path)
            } else {
                false
            }
        })
        .filter_map(Result::ok)
        .map(|entry| entry.into_path())
        .filter(|path| {
            path.is_file() && path.extension().is_some_and(asset::is_supported_extension)
        })
        .collect()
}

/// Whether `path` matches `glob`, which is relative to the project directory.
fn matches_glob(glob: Option<&Glob>, project_dir: &Path, path: &Path) -> bool {
    glob.is_some_and(|glob| {
        path.strip_prefix(project_dir)
            .is_ok_and(|project_path| glob.is_match(project_path))
    })
}

async fn process_entry(
    state: Arc<InputState>,
    path: &Path,
    tx: &UnboundedSender<super::Event>,
) -> anyhow::Result<()> {
    debug!("Handling entry: {}", path.display());

    let rel_path = path.relative_to(&state.input_prefix)?;

    let data = fs::read(path).await?;

    let is_fbx_animation = rel_path.extension() == Some("fbx")
        && matches_glob(state.fbx_animations.as_ref(), &state.project_dir, path);

    let mut asset = if is_fbx_animation {
        let rel_path = rel_path.clone();
        tokio::task::spawn_blocking(move || Asset::new_fbx_animation(rel_path, data.into())).await?
    } else {
        Asset::new(rel_path.clone(), data.into())
    }
    .context("Failed to create asset")?;

    let is_instance_model = matches_glob(state.instance_models.as_ref(), &state.project_dir, path);
    if is_instance_model {
        asset.mark_instance_model()?;
    }
    if asset.is_fbx_model()
        && let Some(paths) = state.beside.get(path)
    {
        let mut files = BTreeMap::new();
        for (name, beside_path) in paths {
            let bytes = fs::read(beside_path)
                .await
                .with_context(|| format!("Failed to read {}", beside_path.display()))?;
            files.insert(name.clone(), bytes);
        }
        asset.set_beside(files);
    }

    let lockfile_entry = if is_instance_model {
        None
    } else {
        state
            .params
            .existing_lockfile
            .get(&state.input_name, &asset.hash)
    };

    // An FBX model an older Asphalt uploaded has its meshes turned from their
    // parts, so its entry counts as not uploaded. One that isn't built as a
    // model is still uploaded as it is.
    let is_cloud = matches!(state.params.target, SyncTarget::Cloud { .. });
    let is_outdated = is_cloud
        && asset.is_fbx_model()
        && lockfile_entry.is_some_and(|entry| !entry.is_current_model(&asset.data))
        && build_model(&asset).await.is_ok();
    let lockfile_entry = lockfile_entry.filter(|_| !is_outdated);

    // Each local file, and each model, is named after its own path, so
    // duplicates are written too.
    let is_local = matches!(state.params.target, SyncTarget::Local { .. });
    let is_dry_run = matches!(state.params.target, SyncTarget::Cloud { dry_run: true });

    // Whether a tree would upload anything, which it wouldn't if each of its
    // files is unchanged, or the new images are in the lockfile and it has no
    // new meshes. None if it isn't built as a tree.
    let mut is_tree_uploaded = None;
    if is_dry_run && asset.is_fbx_model() {
        let uploaded = match lockfile_entry {
            None if is_outdated => {
                "would be uploaded again, as an older Asphalt uploaded it with its meshes turned"
                    .to_string()
            }
            None => "would be uploaded, and what Roblox makes of it downloaded".to_string(),
            Some(entry) if entry.parts.is_empty() => format!(
                "is uploaded as {}, and what Roblox made of it would be downloaded",
                entry.asset_id
            ),
            Some(entry) => format!(
                "is uploaded as {}, with what Roblox made of its parts in the lockfile",
                entry.asset_id
            ),
        };
        let state = match build_model(&asset).await {
            Ok(tree) => {
                let new = model::new_files(&tree);
                if new.is_empty() {
                    is_tree_uploaded = Some(false);
                    "wouldn't be uploaded, as each of its files is unchanged".to_string()
                } else {
                    let cannot = || format!("{} can't be synced to the cloud", asset.path);
                    let meshes =
                        model::new_meshes(&tree, &new, &asset.data).with_context(cannot)?;
                    let images = model::new_images(&tree, &new).with_context(cannot)?;
                    // One that would fail the sync fails the dry run too.
                    if !meshes.is_empty() {
                        match lockfile_entry {
                            Some(entry) => model::check_shapes(&meshes, &entry.parts)
                                .with_context(|| format!("Uploaded as {}", entry.asset_id))?,
                            None => {
                                model::upload_data(&asset.data, &tree, &meshes)
                                    .with_context(cannot)?;
                            }
                        }
                    }
                    let mut is_image_uploaded = false;
                    let mut listed = HashSet::new();
                    for image in &images {
                        if !listed.insert(image.hash) {
                            continue;
                        }
                        match state
                            .params
                            .existing_lockfile
                            .get(&state.input_name, &image.hash)
                        {
                            Some(entry) => info!(
                                "Dry run: image {} of model {} is uploaded as {}",
                                image.name, asset.path, entry.asset_id
                            ),
                            None => {
                                is_image_uploaded = true;
                                info!(
                                    "Dry run: image {} of model {} would be uploaded",
                                    image.name, asset.path
                                );
                            }
                        }
                    }
                    is_tree_uploaded =
                        Some(is_image_uploaded || (!meshes.is_empty() && lockfile_entry.is_none()));
                    if meshes.is_empty() {
                        "wouldn't be uploaded, as it has no new meshes".to_string()
                    } else {
                        uploaded
                    }
                }
            }
            Err(_) => uploaded,
        };
        info!("Dry run: model {} {state}", asset.path);
    }

    if is_dry_run && is_instance_model {
        info!(
            "Dry run: model {} is written as an instance, and not uploaded",
            asset.path
        );
    }

    if !is_local && !asset.is_fbx_model() && !is_instance_model {
        let mut seen_hashes = state.seen_hashes.lock().await;

        match seen_hashes.entry(asset.hash) {
            hash_map::Entry::Occupied(entry) => {
                let seen_path = entry.get();
                let rel_seen_path = seen_path.relative_to(&state.input_prefix)?;

                debug!("Duplicate asset found: {} -> {}", rel_path, rel_seen_path);

                let event = super::Event::Finished {
                    state: super::EventState::Duplicate,
                    input_name: state.input_name.clone(),
                    path: path.into(),
                    rel_path: rel_path.clone(),
                    asset_ref: lockfile_entry.map(Into::into),
                    hash: asset.hash,
                    lockfile_entry: None,
                    images: Vec::new(),
                };
                tx.send(event).unwrap();

                return Ok(());
            }
            hash_map::Entry::Vacant(_) => {
                seen_hashes.insert(asset.hash, path.into());
            }
        }
    }

    let always_target = matches!(
        state.params.target,
        SyncTarget::Debug | SyncTarget::Local { .. }
    );
    let is_new =
        always_target || is_tree_uploaded.unwrap_or(lockfile_entry.is_none() && !is_instance_model);

    if is_new {
        let font_db = state.params.font_db.clone();
        let bleed = state.bleed;

        asset = tokio::task::spawn_blocking(move || -> anyhow::Result<Asset> {
            let mut asset = asset;
            asset.process(font_db, bleed)?;
            Ok(asset)
        })
        .await?
        .context("Failed to process asset")?;
    }

    let synced = match state.params.backend {
        Some(ref backend) => {
            backend
                .sync(
                    &state.input_name,
                    &asset,
                    lockfile_entry,
                    &state.params.existing_lockfile,
                )
                .await?
        }
        None => TargetSynced::of(lockfile_entry.map(Into::into)),
    };

    let event = super::Event::Finished {
        state: super::EventState::Synced { new: is_new },
        input_name: state.input_name.clone(),
        path: path.into(),
        rel_path: asset.path.clone(),
        hash: asset.hash,
        asset_ref: synced.asset_ref,
        lockfile_entry: synced.lockfile_entry,
        images: synced.images,
    };
    tx.send(event).unwrap();

    Ok(())
}
