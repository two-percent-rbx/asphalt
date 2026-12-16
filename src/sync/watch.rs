use crate::{
    cli::SyncArgs,
    config::{self, Config},
};
use anyhow::bail;
use indicatif::MultiProgress;
use log::{error, info, warn};
use notify_debouncer_mini::{DebouncedEventBatch, new_debouncer, notify::RecursiveMode};
use std::{path::Path, time::Duration};
use tokio::sync::mpsc;

/// Syncs, then syncs again each time an input file or the config changes,
/// until the process is stopped.
pub async fn watch(args: SyncArgs, mp: MultiProgress) -> anyhow::Result<()> {
    let project_dir = std::path::absolute(&args.project)?;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut debouncer = new_debouncer(Duration::from_millis(200), move |result| {
        let _ = tx.send(result);
    })?;
    debouncer
        .watcher()
        .watch(&project_dir, RecursiveMode::Recursive)?;

    loop {
        if let Err(err) = super::sync_once(args.clone(), mp.clone()).await {
            error!("{err:?}");
        }
        info!("Watching for changes");

        loop {
            let Some(result) = rx.recv().await else {
                bail!("The file watcher stopped");
            };
            let events = match result {
                Ok(DebouncedEventBatch::Events(events)) => events,
                // A rescan, when changes may have been missed
                Ok(_) => break,
                Err(err) => {
                    warn!("File watcher error: {err:?}");
                    continue;
                }
            };

            let config = Config::read_from(args.project.clone()).await.ok();
            if events
                .iter()
                .any(|event| is_watched(&project_dir, config.as_ref(), &event.path))
            {
                break;
            }
        }
    }
}

/// Whether a change to `path` can change what a sync does.
fn is_watched(project_dir: &Path, config: Option<&Config>, path: &Path) -> bool {
    let Ok(rel_path) = path.strip_prefix(project_dir) else {
        return false;
    };
    if rel_path == Path::new(config::FILE_NAME) {
        return true;
    }
    config.is_some_and(|config| {
        config
            .inputs
            .values()
            .any(|input| input.include.is_match(rel_path))
    })
}
