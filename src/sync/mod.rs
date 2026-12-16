use crate::{
    asset::{Asset, AssetRef},
    cli::{SyncArgs, SyncTarget},
    config::Config,
    hash::Hash,
    lockfile::{LockfileEntry, RawLockfile},
    sync::{backend::Backend, collect::collect_events},
};
use anyhow::{Context, bail};
use indicatif::MultiProgress;
use log::{info, warn};
use relative_path::RelativePathBuf;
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
    Cloud(backend::Cloud),
    Debug(backend::Debug),
    Local(backend::Local),
}

impl TargetBackend {
    pub async fn sync(
        &self,
        input_name: &str,
        asset: &Asset,
        lockfile_entry: Option<&LockfileEntry>,
    ) -> anyhow::Result<Option<AssetRef>> {
        match self {
            Self::Cloud(cloud_backend) => cloud_backend.sync(asset, lockfile_entry).await,
            Self::Debug(debug_backend) => debug_backend.sync(asset, lockfile_entry).await,
            Self::Local(local_backend) => {
                local_backend.sync(input_name, asset, lockfile_entry).await
            }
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
    },
    Failed(PathBuf),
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
    sync_once(args, mp).await
}

async fn sync_once(args: SyncArgs, mp: MultiProgress) -> anyhow::Result<()> {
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
        backend::ContentFolder::locate(&config.project_dir)?
    } else {
        None
    };
    let content_path = content.as_ref().map(|content| content.path().to_path_buf());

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
                SyncTarget::Cloud { dry_run: false } => {
                    Some(TargetBackend::Cloud(backend::Cloud::new(params).await?))
                }
                SyncTarget::Cloud { dry_run: true } => None,
                SyncTarget::Debug => Some(TargetBackend::Debug(backend::Debug::new(params).await?)),
                SyncTarget::Local { .. } => Some(TargetBackend::Local(
                    backend::Local::new(&config, content).await?,
                )),
            }
        },
    };

    walk::walk(params, &config, &event_tx).await;
    drop(event_tx);

    let results = collector_handle.await??;

    if matches!(target, SyncTarget::Cloud { dry_run: true }) {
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

    if is_local {
        clean_local_folders(
            &config,
            content_path.as_deref(),
            &results.input_sources,
            results.any_failed,
        )
        .await?;
    }

    for (input_name, source) in results.input_sources {
        let input = config
            .inputs
            .get(&input_name)
            .context("Failed to find input for codegen input")?;

        let local_root = if is_local {
            Some(
                local_root(
                    &input.output_path,
                    input.output_basename(&input_name),
                    &input.local_path(&input_name),
                )
                .with_context(|| format!("Bad local_path for input {input_name}"))?,
            )
        } else {
            None
        };

        let mut langs_to_generate = vec![codegen::Language::Luau];

        if config.codegen.typescript {
            langs_to_generate.push(codegen::Language::TypeScript);
        }

        for lang in langs_to_generate {
            let node = codegen::create_node(&source, &config.codegen);
            let ext = match lang {
                codegen::Language::Luau => "luau",
                codegen::Language::TypeScript => "d.ts",
            };
            let code = codegen::generate_code(lang, &input_name, &node, local_root.as_deref())?;

            let output_path = config.project_dir.join(&input.output_path);
            let base_name = input.output_basename(&input_name);
            backend::local::write_if_changed(
                &output_path.join(format!("{base_name}.{ext}")),
                code.as_bytes(),
            )
            .await?;
        }
    }

    if results.any_failed {
        bail!("Some assets failed to sync")
    }

    Ok(())
}

/// Deletes the instance files, and the files in Studio's content folder, that
/// no input file wrote this run.
async fn clean_local_folders(
    config: &Config,
    content_path: Option<&std::path::Path>,
    input_sources: &HashMap<String, codegen::NodeSource>,
    any_failed: bool,
) -> anyhow::Result<()> {
    let mut content_files = HashSet::<RelativePathBuf>::new();

    for (input_name, input) in &config.inputs {
        let mut written = HashMap::<&RelativePathBuf, &RelativePathBuf>::new();

        for (source_path, asset_ref) in input_sources.get(input_name).into_iter().flatten() {
            let instance = match asset_ref {
                AssetRef::Local(instance) => instance,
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
        let folder = config.project_dir.join(input.local_path(input_name));
        backend::local::clean(
            &folder,
            backend::local::FileKind::Instance,
            &expected,
            any_failed,
        )
        .await?;
    }

    if let Some(content_path) = content_path {
        backend::content::clean(content_path, &content_files, any_failed).await?;
    }

    Ok(())
}

/// A Luau expression for the input's local folder, found from its generated
/// module by the path between them. An `init` module is its folder's instance.
fn local_root(
    output_path: &std::path::Path,
    output_basename: &str,
    local_path: &std::path::Path,
) -> anyhow::Result<String> {
    let output_path = backend::local::normalize(output_path)?;
    let local_path = backend::local::normalize(local_path)?;

    let output_names: Vec<&str> = output_path.iter().collect();
    let local_names: Vec<&str> = local_path.iter().collect();
    let shared = output_names
        .iter()
        .zip(&local_names)
        .take_while(|(a, b)| a == b)
        .count();

    let mut root = if output_basename == "init" {
        "script".to_string()
    } else {
        "(script.Parent :: Instance)".to_string()
    };
    for _ in shared..output_names.len() {
        root = format!("({root}.Parent :: Instance)");
    }
    for name in &local_names[shared..] {
        root = format!("{root}:WaitForChild({})", codegen::luau_string(name));
    }

    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::local_root;
    use std::path::Path;

    #[test]
    fn local_root_beside_the_module() {
        assert_eq!(
            local_root(
                Path::new("src/shared"),
                "assets",
                Path::new("src/shared/assets_local")
            )
            .unwrap(),
            "(script.Parent :: Instance):WaitForChild(\"assets_local\")"
        );
    }

    #[test]
    fn local_root_of_an_init_module() {
        assert_eq!(
            local_root(
                Path::new("src/assets"),
                "init",
                Path::new("src/assets/assets_local")
            )
            .unwrap(),
            "script:WaitForChild(\"assets_local\")"
        );
    }

    #[test]
    fn local_root_elsewhere() {
        assert_eq!(
            local_root(
                Path::new("src/shared"),
                "assets",
                Path::new("./src/local/assets")
            )
            .unwrap(),
            "((script.Parent :: Instance).Parent :: Instance):WaitForChild(\"local\"):WaitForChild(\"assets\")"
        );
    }
}
