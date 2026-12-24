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

/// Uploads each asset. An FBX model is built with rbx-fbx and uploaded turned
/// (see `upright`), its parts given the meshes Roblox made of the upload, and written to the input's
/// folder module as `sync local` writes it.
pub struct Cloud {
    client: WebApiClient,
    /// The folder modules, or why they can't be used, which only matters
    /// once a model is written
    folders: Result<InstanceFolders, String>,
    /// Each asset uploaded this sync, by input and hash, so FBX models with
    /// the same bytes, which aren't deduplicated, upload once
    uploads: Cells<(String, Hash), Upload>,
    /// What Roblox made of each uploaded model downloaded this sync, by id
    downloads: Cells<u64, model::RobloxParts>,
}

/// An upload's id, and the bytes that were uploaded.
#[derive(Clone)]
struct Upload {
    asset_id: u64,
    data: Bytes,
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

        let model = if asset.is_fbx_model() {
            match build_model(asset).await {
                Ok(model) => Some(model),
                Err(err) => {
                    warn!(
                        "{} isn't built as a model, so it's its uploaded id: {err:#}. If it's an animation, add it to fbx_animations",
                        asset.path
                    );
                    None
                }
            }
        } else {
            None
        };

        let (mut lockfile_entry, upload) = match lockfile_entry {
            Some(entry) => (entry.clone(), None),
            None => {
                let upload = self.upload(input_name, asset, model.as_ref()).await?;
                (LockfileEntry::new(upload.asset_id), Some(upload))
            }
        };

        let Some(model) = model else {
            return Ok(Synced {
                asset_ref: AssetRef::Cloud(lockfile_entry.asset_id),
                lockfile_entry: Some(lockfile_entry),
            });
        };

        match self
            .sync_model(input_name, asset, model, &mut lockfile_entry, upload)
            .await
        {
            Ok(asset_ref) => Ok(Synced {
                asset_ref,
                lockfile_entry: Some(lockfile_entry),
            }),
            Err(err) => Err(err.context(Uploaded {
                hash: asset.hash,
                lockfile_entry,
            })),
        }
    }

    /// Uploads the asset, or the FBX `model` was built from as Roblox needs it.
    async fn upload(
        &self,
        input_name: &str,
        asset: &Asset,
        model: Option<&rbx_fbx::Model>,
    ) -> anyhow::Result<Upload> {
        let upload = cell(&self.uploads, (input_name.to_string(), asset.hash)).await;
        let uploaded = upload
            .get_or_try_init(|| async {
                let mut asset = asset.clone();
                if let Some(model) = model {
                    asset.data = model::upload_data(&asset.data, model)?.into();
                }
                debug!("Uploading {}", asset.path);
                anyhow::Ok(Upload {
                    asset_id: self.client.upload(&asset).await?,
                    data: asset.data,
                })
            })
            .await;
        match uploaded {
            Ok(upload) => Ok(upload.clone()),
            Err(err) => bail!("Failed to upload asset: {err:?}"),
        }
    }

    /// What Roblox made of each part of the model uploaded as `asset_id`.
    /// `uploaded` is the bytes that were, if it was this sync.
    async fn roblox_parts(
        &self,
        asset: &Asset,
        model: &rbx_fbx::Model,
        asset_id: u64,
        uploaded: Option<&Bytes>,
    ) -> anyhow::Result<model::RobloxParts> {
        let download = cell(&self.downloads, asset_id).await;
        let parts = download
            .get_or_try_init(|| async {
                info!(
                    "Downloading what Roblox made of {} ({asset_id})",
                    asset.path
                );
                let data = if let Ok(test) = env::var("ASPHALT_TEST") {
                    // Without its bytes, it stands for an older Asphalt's
                    // upload, of the file as it is.
                    let uploaded = uploaded.filter(|_| test != "sideways");
                    stand_in_roblox_model(uploaded.unwrap_or(&asset.data))?
                } else {
                    self.client.download(asset_id).await?
                };
                model::match_roblox_parts(model, &model::read_roblox_model(&data)?)
            })
            .await?;
        Ok(parts.clone())
    }

    async fn sync_model(
        &self,
        input_name: &str,
        asset: &Asset,
        mut model: rbx_fbx::Model,
        lockfile_entry: &mut LockfileEntry,
        upload: Option<Upload>,
    ) -> anyhow::Result<AssetRef> {
        let folders = match &self.folders {
            Ok(folders) => folders,
            Err(err) => bail!("{err}"),
        };

        if !model::has_every_part(&model, &lockfile_entry.parts) {
            let uploaded = upload.as_ref().map(|upload| &upload.data);
            let mut parts = self
                .roblox_parts(asset, &model, lockfile_entry.asset_id, uploaded)
                .await?;
            // An older Asphalt uploaded the file as it was, which Roblox makes
            // meshes on other axes of. A new upload that's wrong too is an error.
            if upload.is_none() && !model::misshapen_parts(&model, &parts).is_empty() {
                info!(
                    "{} is uploaded again: the meshes Roblox made of it as {} aren't the shape of its parts",
                    asset.path, lockfile_entry.asset_id
                );
                let upload = self.upload(input_name, asset, Some(&model)).await?;
                *lockfile_entry = LockfileEntry::new(upload.asset_id);
                parts = self
                    .roblox_parts(asset, &model, upload.asset_id, Some(&upload.data))
                    .await?;
            }
            model::check_shapes(&model, &parts)?;
            lockfile_entry.parts = parts;
        }

        model::apply_roblox_parts(&mut model, &lockfile_entry.parts)?;
        folders
            .write_model(input_name, &asset.path, &model, Vec::new())
            .await
    }
}

/// Stands in for Roblox's model of the uploaded FBX in tests, by what was
/// measured of its import: each mesh is the file's geometry turned half a turn
/// about Z, in centimetres. rbx-fbx's has the geometry's Y and Z swapped.
fn stand_in_roblox_model(uploaded: &[u8]) -> anyhow::Result<Bytes> {
    let mut model = model::build(uploaded, "model")?;
    for index in 0..model.parts().len() {
        let part = &model.parts()[index];
        let id = Hash::new_from_bytes(&part.mesh).as_u64();
        let [x, y, z] = part.size.map(|value| value * 100.0);
        model.set_mesh_id(index, &format!("rbxassetid://{id}"));
        model.set_initial_size(index, [x, z, y]);
    }
    Ok(model.to_rbxm()?.into())
}
