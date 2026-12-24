use crate::{
    asset::{Asset, AssetRef},
    cli::{SyncArgs, SyncTarget},
    config::Config,
    hash::Hash,
    lockfile::{Lockfile, LockfileEntry, RawLockfile},
    sync::{backend::Backend, collect::collect_events},
};
use anyhow::{Context, bail};
use indicatif::MultiProgress;
use log::{info, warn};
use relative_path::{RelativePath, RelativePathBuf};
use resvg::usvg::fontdb;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::mpsc::{self};

mod backend;
mod codegen;
mod collect;
mod walk;
mod watch;

enum TargetBackend {
    Cloud(Box<backend::Cloud>),
    Debug(backend::Debug),
    Local(backend::Local),
}

/// What a backend gives an asset.
struct TargetSynced {
    asset_ref: Option<AssetRef>,
    /// What the lockfile keeps of the asset, when it's more than the
    /// asset_ref's id
    lockfile_entry: Option<LockfileEntry>,
    /// What the lockfile keeps of each image a model needed, by the hash of
    /// its bytes
    images: Vec<(Hash, LockfileEntry)>,
}

impl TargetSynced {
    fn of(asset_ref: Option<AssetRef>) -> Self {
        Self {
            asset_ref,
            lockfile_entry: None,
            images: Vec::new(),
        }
    }
}

impl TargetBackend {
    pub async fn sync(
        &self,
        input_name: &str,
        asset: &Asset,
        lockfile_entry: Option<&LockfileEntry>,
        lockfile: &Lockfile,
    ) -> anyhow::Result<TargetSynced> {
        match self {
            Self::Cloud(cloud_backend) => {
                let synced = cloud_backend
                    .sync(input_name, asset, lockfile_entry, lockfile)
                    .await?;
                Ok(TargetSynced {
                    asset_ref: Some(synced.asset_ref),
                    lockfile_entry: synced.lockfile_entry,
                    images: synced.images,
                })
            }
            Self::Debug(debug_backend) => Ok(TargetSynced::of(
                debug_backend.sync(asset, lockfile_entry).await?,
            )),
            Self::Local(local_backend) => Ok(TargetSynced::of(
                local_backend
                    .sync(input_name, asset, lockfile_entry, lockfile)
                    .await?,
            )),
        }
    }
}

#[derive(Debug)]
enum Event {
    Discovered(PathBuf),
    InFlight(PathBuf),
    Finished {
        state: EventState,
        input_name: String,
        path: PathBuf,
        rel_path: RelativePathBuf,
        hash: Hash,
        asset_ref: Option<AssetRef>,
        /// What the lockfile keeps of the asset, when it's more than the
        /// asset_ref's id
        lockfile_entry: Option<LockfileEntry>,
        /// What the lockfile keeps of the images of a model, by hash
        images: Vec<(Hash, LockfileEntry)>,
    },
    Failed {
        path: PathBuf,
        /// What the lockfile keeps of the assets that were uploaded before it
        /// failed, with their input and hash
        uploaded: Vec<(String, Hash, LockfileEntry)>,
    },
}

#[derive(Debug)]
enum EventState {
    Synced { new: bool },
    Duplicate,
}

pub async fn sync(args: SyncArgs, mp: MultiProgress) -> anyhow::Result<()> {
    if let SyncTarget::Local { watch: true } = args.target() {
        return watch::watch(args, mp).await;
    }
    sync_once(args, mp, &mut Vec::new()).await
}

/// Syncs once, and adds the folders it wrote in Studio's content folders to
/// `content_written`, even if it fails later.
async fn sync_once(
    args: SyncArgs,
    mp: MultiProgress,
    content_written: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    let config = Config::read_from(args.project.clone()).await?;
    let target = args.target();

    let existing_lockfile = RawLockfile::read_from(&config.project_dir)
        .await?
        .into_lockfile()?;

    let font_db = Arc::new({
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        db
    });

    let content = if matches!(target, SyncTarget::Local { .. }) {
        backend::ContentFolder::locate(&config.project_dir)?.map(Arc::new)
    } else {
        None
    };

    let (event_tx, event_rx) = mpsc::unbounded_channel::<Event>();

    let collector_handle = tokio::spawn({
        let inputs = config.inputs.clone();
        let project_dir = config.project_dir.clone();
        async move { collect_events(event_rx, target, inputs, mp, &project_dir).await }
    });

    let params = walk::Params {
        target,
        existing_lockfile,
        font_db,
        backend: {
            let params = backend::Params {
                api_key: args.api_key,
                creator: config.creator.clone(),
                expected_price: args.expected_price,
                project_dir: config.project_dir.clone(),
            };
            match &target {
                SyncTarget::Cloud { dry_run: false } => Some(TargetBackend::Cloud(Box::new(
                    backend::Cloud::new(params, &config)?,
                ))),
                SyncTarget::Cloud { dry_run: true } => None,
                SyncTarget::Debug => Some(TargetBackend::Debug(backend::Debug::new(params).await?)),
                SyncTarget::Local { .. } => Some(TargetBackend::Local(
                    backend::Local::new(&config, content.clone()).await?,
                )),
            }
        },
    };

    walk::walk(params, &config, &event_tx).await;
    drop(event_tx);
    if let Some(content) = &content {
        content_written.extend(content.written().await);
    }

    let results = collector_handle.await??;

    if matches!(target, SyncTarget::Cloud { dry_run: true }) {
        if results.any_failed {
            bail!("Some assets failed to sync")
        }
        if results.new_count > 0 {
            bail!("Dry run: {} new assets would be synced", results.new_count)
        } else {
            info!("Dry run: No new assets would be synced");
            return Ok(());
        }
    }

    if target.write_on_sync() {
        results.new_lockfile.write_to(&config.project_dir).await?;
    }

    let is_local = matches!(target, SyncTarget::Local { .. });

    // Local writes every input as a folder module. Cloud writes one only for
    // an input with instances, its models, or that had them before a failed
    // sync, whose files are kept. Nothing is written or deleted through a link
    // from the output_path down.
    let mut folder_modules = HashSet::<&str>::new();
    for (input_name, input) in &config.inputs {
        let has_instances = results.input_sources.get(input_name).is_some_and(|source| {
            source
                .values()
                .any(|asset_ref| matches!(asset_ref, AssetRef::Local(_)))
        });
        let output_dir = config.project_dir.join(&input.output_path);
        let base_name = RelativePath::new(input.output_basename(input_name));
        let kept_after_failure = results.any_failed
            && fs_err::symlink_metadata(
                base_name
                    .join(backend::local::MANIFEST_NAME)
                    .to_logical_path(&output_dir),
            )
            .is_ok();
        if !(is_local || has_instances || kept_after_failure) {
            continue;
        }
        backend::local::check_no_links(&output_dir, &base_name.join(backend::local::MANIFEST_NAME))
            .await
            .with_context(|| format!("Can't use the folder module of input {input_name}"))?;
        folder_modules.insert(input_name);
    }

    clean_local_folders(
        &config,
        &folder_modules,
        content.as_deref(),
        &results.input_sources,
        results.any_failed,
    )
    .await?;

    for (input_name, source) in &results.input_sources {
        let input = config
            .inputs
            .get(input_name)
            .context("Failed to find input for codegen input")?;

        let output_path = config.project_dir.join(&input.output_path);
        let base_name = input.output_basename(input_name);
        let is_folder_module = folder_modules.contains(input_name.as_str());

        let mut langs_to_generate = vec![codegen::Language::Luau];

        if config.codegen.typescript {
            langs_to_generate.push(codegen::Language::TypeScript);
        }

        for lang in langs_to_generate {
            let node = codegen::create_node(source, &config.codegen);
            let code = codegen::generate_code(lang, input_name, &node, is_folder_module)?;

            if is_folder_module {
                let (file, header) = match lang {
                    codegen::Language::Luau => ("init.luau", codegen::LUAU_HEADER),
                    codegen::Language::TypeScript => ("index.d.ts", codegen::TYPESCRIPT_HEADER),
                };
                backend::local::write_generated(
                    &output_path,
                    base_name,
                    file,
                    header,
                    code.as_bytes(),
                )
                .await?;
            } else {
                let ext = match lang {
                    codegen::Language::Luau => "luau",
                    codegen::Language::TypeScript => "d.ts",
                };
                backend::local::write_if_changed(
                    &output_path.join(format!("{base_name}.{ext}")),
                    code.as_bytes(),
                )
                .await?;
            }
        }

        if !is_folder_module {
            backend::local::remove_folder_module(&output_path, base_name).await?;
        }
    }

    if results.any_failed {
        bail!("Some assets failed to sync")
    }

    Ok(())
}

/// Deletes the instance files of each folder module, and the files in Studio's
/// content folder, that no input file wrote this run.
async fn clean_local_folders(
    config: &Config,
    folder_modules: &HashSet<&str>,
    content: Option<&backend::ContentFolder>,
    input_sources: &HashMap<String, codegen::NodeSource>,
    any_failed: bool,
) -> anyhow::Result<()> {
    let mut content_files = HashSet::<RelativePathBuf>::new();

    for (input_name, input) in &config.inputs {
        if !folder_modules.contains(input_name.as_str()) {
            continue;
        }
        let mut written = HashMap::<&RelativePathBuf, &RelativePathBuf>::new();

        for (source_path, asset_ref) in input_sources.get(input_name).into_iter().flatten() {
            let instance = match asset_ref {
                AssetRef::Local(instance) => {
                    content_files.extend(instance.content_files.iter().cloned());
                    instance
                }
                AssetRef::Content(file) => {
                    content_files.insert(file.file.clone());
                    continue;
                }
                AssetRef::Cloud(_) => continue,
            };
            if let Some(other_path) = written.insert(&instance.path, source_path) {
                bail!(
                    "{other_path} and {source_path} in input {input_name} are both written to {}",
                    instance.path
                );
            }
        }

        if any_failed {
            warn!("Some assets failed, so stale instances in input {input_name} are kept");
        }

        let expected: HashSet<RelativePathBuf> = written.into_keys().cloned().collect();
        let folder = config.project_dir.join(input.module_folder(input_name));
        backend::local::clean(
            &folder,
            backend::local::FileKind::Instance,
            &expected,
            any_failed,
        )
        .await?;
    }

    if let Some(content) = content {
        content.clean(&content_files, any_failed).await?;
    }

    Ok(())
}
