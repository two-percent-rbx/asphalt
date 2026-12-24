use crate::{
    cli::SyncArgs,
    config::{self, Config},
    lockfile,
    sync::backend::content::Installs,
};
use anyhow::bail;
use indicatif::MultiProgress;
use log::{error, info, warn};
use notify_debouncer_mini::{
    DebouncedEventBatch, new_debouncer,
    notify::{RecursiveMode, Watcher},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{MissedTickBehavior, interval},
};

/// How often to look for a Studio update, whose folders aren't watched.
const INSTALLS_INTERVAL: Duration = Duration::from_secs(5);

/// Syncs, then syncs again each time an input file, the config or the
/// lockfile changes, or Studio updates, until the process is stopped.
pub async fn watch(args: SyncArgs, mp: MultiProgress) -> anyhow::Result<()> {
    let project_dir = std::path::absolute(&args.project)?;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut debouncer = new_debouncer(Duration::from_millis(200), move |result| {
        let _ = tx.send(result);
    })?;
    let mut watched = BTreeMap::new();
    let mut installs_check = interval(INSTALLS_INTERVAL);
    installs_check.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        let config = Config::read_from(args.project.clone()).await.ok();
        update_watches(
            debouncer.watcher(),
            &mut watched,
            wanted_watches(&project_dir, config.as_ref()),
        );

        let mut installs = Installs::find();
        if let Err(err) = super::sync_once(args.clone(), mp.clone()).await {
            error!("{err:?}");
        }
        installs.note_written(&args.project);
        info!("Watching for changes");

        loop {
            let result = tokio::select! {
                result = rx.recv() => match result {
                    Some(result) => result,
                    None => bail!("The file watcher stopped"),
                },
                _ = installs_check.tick() => {
                    if installs.have_changed() {
                        info!("Studio was updated, so its content folder is written again");
                        break;
                    }
                    continue;
                }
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
            update_watches(
                debouncer.watcher(),
                &mut watched,
                wanted_watches(&project_dir, config.as_ref()),
            );
        }
    }
}

/// The project directory, for the config and the lockfile, and each input's
/// prefix, by whether it's watched recursively. Only the inputs are watched
/// recursively, so folders like `node_modules` and `.git` are left out.
fn wanted_watches(project_dir: &Path, config: Option<&Config>) -> BTreeMap<PathBuf, bool> {
    let mut wanted = BTreeMap::from([(project_dir.to_path_buf(), false)]);
    for input in config.into_iter().flat_map(|config| config.inputs.values()) {
        let prefix = project_dir.join(input.include.get_prefix());
        if prefix.is_dir() {
            wanted.insert(prefix, true);
        }
    }
    wanted
}

fn update_watches(
    watcher: &mut dyn Watcher,
    watched: &mut BTreeMap<PathBuf, bool>,
    wanted: BTreeMap<PathBuf, bool>,
) {
    watched.retain(|path, is_recursive| {
        if wanted.get(path) == Some(is_recursive) {
            return true;
        }
        let _ = watcher.unwatch(path);
        false
    });

    for (path, is_recursive) in wanted {
        if watched.contains_key(&path) {
            continue;
        }
        let mode = if is_recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        match watcher.watch(&path, mode) {
            Ok(()) => {
                watched.insert(path, is_recursive);
            }
            Err(err) => warn!("Can't watch {}: {err}", path.display()),
        }
    }
}

/// Whether a change to `path` can change what a sync does.
fn is_watched(project_dir: &Path, config: Option<&Config>, path: &Path) -> bool {
    let Ok(rel_path) = path.strip_prefix(project_dir) else {
        return false;
    };
    if rel_path == Path::new(config::FILE_NAME) || rel_path == Path::new(lockfile::FILE_NAME) {
        return true;
    }
    config.is_some_and(|config| {
        config.inputs.values().any(|input| {
            input.include.is_match(rel_path)
                || is_image_under(&input.include.get_prefix(), rel_path)
        })
    })
}

/// Whether `rel_path` is an image in the folder `prefix`, which an FBX model
/// there may read as a file beside it, though the input doesn't match it.
fn is_image_under(prefix: &Path, rel_path: &Path) -> bool {
    rel_path.starts_with(prefix)
        && rel_path.extension().is_some_and(|ext| {
            ["png", "jpg", "jpeg", "tga", "bmp"]
                .iter()
                .any(|image| ext.eq_ignore_ascii_case(image))
        })
}

#[cfg(test)]
mod tests {
    use super::is_image_under;
    use std::path::Path;

    #[test]
    fn an_image_in_an_input_s_folder_is_watched() {
        let prefix = Path::new("assets/models");
        assert!(is_image_under(prefix, Path::new("assets/models/gear.png")));
        assert!(is_image_under(
            prefix,
            Path::new("assets/models/gear.fbm/Sign.TextureContent.PNG")
        ));
        assert!(!is_image_under(prefix, Path::new("assets/models/gear.txt")));
        assert!(!is_image_under(prefix, Path::new("assets/images/gear.png")));
    }
}
