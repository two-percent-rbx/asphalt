use crate::{
    asset::{self, Asset},
    cli::SyncTarget,
    config::Config,
    glob::Glob,
    hash::Hash,
    lockfile::Lockfile,
    model,
    sync::{
        TargetBackend,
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
        HashMap,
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
}

pub async fn walk(params: Params, config: &Config, tx: &UnboundedSender<super::Event>) {
    let params = Arc::new(params);

    for (input_name, input) in &config.inputs {
        let input_prefix = config.project_dir.join(input.include.get_prefix());

        let state = Arc::new(InputState {
            params: params.clone(),
            input_name: input_name.clone(),
            input_prefix: input_prefix.clone(),
            seen_hashes: Arc::new(Mutex::new(HashMap::new())),
            bleed: input.bleed,
            project_dir: config.project_dir.clone(),
            fbx_animations: input.fbx_animations.clone(),
            instance_models: input.instance_models.clone(),
        });

        let mut join_set = JoinSet::new();
        let semaphore = Arc::new(Semaphore::new(50));

        for entry in WalkDir::new(&input_prefix)
            .into_iter()
            .filter_entry(|entry| {
                let path = entry.path();
                if path == input_prefix {
                    return true;
                }
                if entry.file_type().is_dir() {
                    return true;
                }
                if let Ok(rel_path) = path.strip_prefix(&config.project_dir) {
                    input.include.is_match(rel_path)
                } else {
                    false
                }
            })
        {
            let Ok(entry) = entry else { continue };

            let path = entry.into_path();
            if !path.is_file() {
                continue;
            }
            let Some(ext) = path.extension() else {
                continue;
            };
            if !asset::is_supported_extension(ext) {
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
                    let uploaded = e.downcast_ref::<Uploaded>().map(|uploaded| {
                        (
                            state.input_name.clone(),
                            uploaded.hash,
                            uploaded.lockfile_entry.clone(),
                        )
                    });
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

async fn process_entry(
    state: Arc<InputState>,
    path: &Path,
    tx: &UnboundedSender<super::Event>,
) -> anyhow::Result<()> {
    debug!("Handling entry: {}", path.display());

    let rel_path = path.relative_to(&state.input_prefix)?;

    let data = fs::read(path).await?;

    let is_fbx_animation = rel_path.extension() == Some("fbx")
        && state.fbx_animations.as_ref().is_some_and(|glob| {
            path.strip_prefix(&state.project_dir)
                .is_ok_and(|project_path| glob.is_match(project_path))
        });

    let mut asset = if is_fbx_animation {
        let rel_path = rel_path.clone();
        tokio::task::spawn_blocking(move || Asset::new_fbx_animation(rel_path, data.into())).await?
    } else {
        Asset::new(rel_path.clone(), data.into())
    }
    .context("Failed to create asset")?;

    let is_instance_model = state.instance_models.as_ref().is_some_and(|glob| {
        path.strip_prefix(&state.project_dir)
            .is_ok_and(|project_path| glob.is_match(project_path))
    });
    if is_instance_model {
        asset.mark_instance_model()?;
    }

    let lockfile_entry = if is_instance_model {
        None
    } else {
        state
            .params
            .existing_lockfile
            .get(&state.input_name, &asset.hash)
    };

    // An FBX model an older Asphalt uploaded as it was has its meshes on their
    // sides, so its entry counts as not uploaded. One that isn't built as a
    // model is still uploaded as it is.
    let is_cloud = matches!(state.params.target, SyncTarget::Cloud { .. });
    let model = if is_cloud && asset.is_fbx_model() {
        build_model(&asset).await.ok()
    } else {
        None
    };
    let is_outdated =
        model.is_some() && lockfile_entry.is_some_and(|entry| !entry.is_current_model());
    let lockfile_entry = lockfile_entry.filter(|_| !is_outdated);

    // Each local file, and each model, is named after its own path, so
    // duplicates are written too.
    let is_local = matches!(state.params.target, SyncTarget::Local { .. });
    let is_dry_run = matches!(state.params.target, SyncTarget::Cloud { dry_run: true });

    if is_dry_run && asset.is_fbx_model() {
        // One that would fail the sync fails the dry run too.
        if let Some(model) = &model {
            match lockfile_entry {
                Some(entry) => model::check_shapes(model, &entry.parts)
                    .with_context(|| format!("Uploaded as {}", entry.asset_id))?,
                None => {
                    model::upload_data(&asset.data, model)?;
                }
            }
        }
        info!(
            "Dry run: model {} {}",
            asset.path,
            match lockfile_entry {
                None if is_outdated => "would be uploaded again, as an older Asphalt uploaded it with its meshes on their sides".to_string(),
                None => "would be uploaded, and what Roblox makes of it downloaded".to_string(),
                Some(entry) if entry.parts.is_empty() => format!(
                    "is uploaded as {}, and what Roblox made of it would be downloaded",
                    entry.asset_id
                ),
                Some(entry) => format!(
                    "is uploaded as {}, with what Roblox made of its parts in the lockfile",
                    entry.asset_id
                ),
            }
        );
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
    let is_new = always_target || (lockfile_entry.is_none() && !is_instance_model);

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

    let (asset_ref, new_lockfile_entry) = match state.params.backend {
        Some(ref backend) => {
            backend
                .sync(&state.input_name, &asset, lockfile_entry)
                .await?
        }
        None => (lockfile_entry.map(Into::into), None),
    };

    let event = super::Event::Finished {
        state: super::EventState::Synced { new: is_new },
        input_name: state.input_name.clone(),
        path: path.into(),
        rel_path: asset.path.clone(),
        hash: asset.hash,
        asset_ref,
        lockfile_entry: new_lockfile_entry,
    };
    tx.send(event).unwrap();

    Ok(())
}
