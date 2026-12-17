use super::{
    Params,
    local::{InstanceFolders, build_model},
};
use crate::{
    asset::{Asset, AssetRef},
    config::Config,
    hash::Hash,
    lockfile::LockfileEntry,
    model,
    web_api::WebApiClient,
};
use anyhow::{Context, bail};
use bytes::Bytes;
use log::{debug, info, warn};
use std::{collections::HashMap, env, fmt, hash::Hash as StdHash, sync::Arc};
use tokio::sync::{Mutex, OnceCell};

/// Uploads each asset. An FBX model is then built with rbx-fbx, its parts
/// given the meshes Roblox made of the upload, and written to the input's
/// folder module as `sync local` writes it.
pub struct Cloud {
    client: WebApiClient,
    /// The folder modules, or why they can't be used, which only matters
    /// once a model is written
    folders: Result<InstanceFolders, String>,
    /// The id of each asset uploaded this sync, by input and hash, so FBX
    /// models with the same bytes, which aren't deduplicated, upload once
    uploads: Cells<(String, Hash), u64>,
    /// What Roblox made of each uploaded model downloaded this sync, by id
    downloads: Cells<u64, model::RobloxParts>,
}

/// A value per key, which the first to ask for it makes and the rest wait for.
type Cells<K, V> = Mutex<HashMap<K, Arc<OnceCell<V>>>>;

/// The cell for `key`, made empty the first time it's asked for.
async fn cell<K: Eq + StdHash, V>(cells: &Cells<K, V>, key: K) -> Arc<OnceCell<V>> {
    cells.lock().await.entry(key).or_default().clone()
}

/// What a sync gives an asset: its reference in the generated code, and what
/// the lockfile keeps of it.
pub struct Synced {
    pub asset_ref: AssetRef,
    /// None for an instance model, which isn't uploaded
    pub lockfile_entry: Option<LockfileEntry>,
}

/// The context of an error after an asset was uploaded, which carries what the
/// lockfile keeps of it under its hash, so it isn't uploaded again.
#[derive(Debug)]
pub struct Uploaded {
    pub hash: Hash,
    pub lockfile_entry: LockfileEntry,
}

impl fmt::Display for Uploaded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Uploaded as {}, but its model couldn't be built",
            self.lockfile_entry.asset_id
        )
    }
}

impl Cloud {
    pub fn new(params: Params, config: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            client: WebApiClient::new(
                params
                    .api_key
                    .context("An API key is required to use the Cloud backend")?,
                params.creator,
                params.expected_price,
            ),
            folders: InstanceFolders::new(config).map_err(|err| format!("{err:#}")),
            uploads: Mutex::new(HashMap::new()),
            downloads: Mutex::new(HashMap::new()),
        })
    }

    pub async fn sync(
        &self,
        input_name: &str,
        asset: &Asset,
        lockfile_entry: Option<&LockfileEntry>,
    ) -> anyhow::Result<Synced> {
        if asset.is_instance_model {
            let folders = match &self.folders {
                Ok(folders) => folders,
                Err(err) => bail!("{err}"),
            };
            return Ok(Synced {
                asset_ref: folders.write_instance(input_name, asset).await?,
                lockfile_entry: None,
            });
        }

        let lockfile_entry = match lockfile_entry {
            Some(entry) => entry.clone(),
            None => {
                let upload = cell(&self.uploads, (input_name.to_string(), asset.hash)).await;
                let uploaded = upload
                    .get_or_try_init(|| async {
                        debug!("Uploading {}", asset.path);
                        self.client.upload(asset).await
                    })
                    .await;
                match uploaded {
                    Ok(id) => LockfileEntry::new(*id),
                    Err(err) => bail!("Failed to upload asset: {err:?}"),
                }
            }
        };

        if !asset.is_fbx_model() {
            return Ok(Synced {
                asset_ref: AssetRef::Cloud(lockfile_entry.asset_id),
                lockfile_entry: Some(lockfile_entry),
            });
        }

        let model = match build_model(asset).await {
            Ok(model) => model,
            Err(err) => {
                warn!(
                    "{} isn't built as a model, so it's its uploaded id: {err:#}. If it's an animation, add it to fbx_animations",
                    asset.path
                );
                return Ok(Synced {
                    asset_ref: AssetRef::Cloud(lockfile_entry.asset_id),
                    lockfile_entry: Some(lockfile_entry),
                });
            }
        };

        self.sync_model(input_name, asset, model, lockfile_entry.clone())
            .await
            .map_err(|err| {
                err.context(Uploaded {
                    hash: asset.hash,
                    lockfile_entry,
                })
            })
    }

    async fn sync_model(
        &self,
        input_name: &str,
        asset: &Asset,
        mut model: rbx_fbx::Model,
        mut lockfile_entry: LockfileEntry,
    ) -> anyhow::Result<Synced> {
        let folders = match &self.folders {
            Ok(folders) => folders,
            Err(err) => bail!("{err}"),
        };

        if !model::has_every_part(&model, &lockfile_entry.parts) {
            let asset_id = lockfile_entry.asset_id;
            let download = cell(&self.downloads, asset_id).await;
            let parts = download
                .get_or_try_init(|| async {
                    info!("Downloading what Roblox made of {} ({asset_id})", asset.path);
                    let data = if env::var("ASPHALT_TEST").is_ok() {
                        stand_in_roblox_model(asset).await?
                    } else {
                        self.client.download(asset_id).await?
                    };
                    let roblox = model::read_roblox_model(&data)?;
                    let matched = model::match_roblox_parts(&model, &roblox)?;
                    for name in &matched.turned {
                        warn!(
                            "{}: Roblox's import turned part {name} where rbx-fbx didn't, or the reverse, so its mesh may show turned",
                            asset.path
                        );
                    }
                    anyhow::Ok(matched.parts)
                })
                .await?;
            lockfile_entry.parts = parts.clone();
        }

        model::apply_roblox_parts(&mut model, &lockfile_entry.parts)?;
        let asset_ref = folders
            .write_model(input_name, &asset.path, &model, Vec::new())
            .await?;
        Ok(Synced {
            asset_ref,
            lockfile_entry: Some(lockfile_entry),
        })
    }
}

/// Stands in for Roblox's model of an uploaded FBX in tests: rbx-fbx's, each
/// part with a made-up mesh id and its size in centimetres, as Roblox keeps
/// the file's units.
async fn stand_in_roblox_model(asset: &Asset) -> anyhow::Result<Bytes> {
    let mut model = build_model(asset).await?;
    for index in 0..model.parts().len() {
        let part = &model.parts()[index];
        let id = Hash::new_from_bytes(&part.mesh).as_u64();
        let size = part.size.map(|value| value * 100.0);
        model.set_mesh_id(index, &format!("rbxassetid://{id}"));
        model.set_initial_size(index, size);
    }
    Ok(model.to_rbxm()?.into())
}
