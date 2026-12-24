use super::{
    Params,
    local::{InstanceFolders, build_model},
};
use crate::{
    asset::{Asset, AssetRef},
    config::Config,
    hash::Hash,
    lockfile::{Lockfile, LockfileEntry},
    model,
    web_api::WebApiClient,
};
use anyhow::{Context, bail};
use bytes::Bytes;
use log::{debug, info, warn};
use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{Content, Variant, Vector3},
};
use relative_path::RelativePathBuf;
use std::{collections::HashMap, env, fmt, hash::Hash as StdHash, sync::Arc};
use tokio::sync::{Mutex, OnceCell};

/// Uploads each asset. An FBX model is read with rbx-fbx: one whose files
/// are all unchanged keeps their ids and isn't uploaded. Each of its new
/// images is uploaded as an image, and the FBX itself, turned (see
/// `upright`), if it has new meshes, which are given those Roblox made of the
/// upload. It's written to the input's folder module as `sync local` writes it.
pub struct Cloud {
    client: WebApiClient,
    /// Whether each input alpha bleeds its images
    bleed: HashMap<String, bool>,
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
    /// What the lockfile keeps of each new image of a model, by the hash of
    /// its bytes, whether it was uploaded now or before
    pub images: Vec<(Hash, LockfileEntry)>,
}

/// The context of an error after assets were uploaded, which carries what the
/// lockfile keeps of each under its hash, so it isn't uploaded again.
#[derive(Debug)]
pub struct Uploaded {
    pub entries: Vec<(Hash, LockfileEntry)>,
}

impl fmt::Display for Uploaded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<String> = self
            .entries
            .iter()
            .map(|(_, entry)| entry.asset_id.to_string())
            .collect();
        write!(
            f,
            "Uploaded as {}, but its model couldn't be built",
            ids.join(", ")
        )
    }
}

/// What a model's sync has uploaded or found in the lockfile so far.
#[derive(Default)]
struct Kept {
    images: Vec<(Hash, LockfileEntry)>,
    model: Option<LockfileEntry>,
}

/// The new files of an FBX model's tree, and the tree they go into.
struct NewFiles {
    tree: rbx_fbx::Tree,
    images: Vec<model::NewImage>,
    meshes: Vec<model::NewMesh>,
    /// The FBX's bytes as they're uploaded, if it has to be
    upload: Option<Asset>,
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
            bleed: config
                .inputs
                .iter()
                .map(|(name, input)| (name.clone(), input.bleed))
                .collect(),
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
        lockfile: &Lockfile,
    ) -> anyhow::Result<Synced> {
        if asset.is_instance_model {
            return Ok(Synced {
                asset_ref: self.folders()?.write_instance(input_name, asset).await?,
                lockfile_entry: None,
                images: Vec::new(),
            });
        }

        if asset.is_fbx_model() {
            match build_model(asset).await {
                Ok(tree) => {
                    return self
                        .sync_model(input_name, asset, tree, lockfile_entry, lockfile)
                        .await;
                }
                Err(err) => warn!(
                    "{} isn't built as a model, so it's its uploaded id: {err:#}. If it's an animation, add it to fbx_animations",
                    asset.path
                ),
            }
        }

        let lockfile_entry = match lockfile_entry {
            Some(entry) => entry.clone(),
            None => LockfileEntry::new(self.upload(input_name, asset).await?.asset_id),
        };
        Ok(Synced {
            asset_ref: AssetRef::Cloud(lockfile_entry.asset_id),
            lockfile_entry: Some(lockfile_entry),
            images: Vec::new(),
        })
    }

    fn folders(&self) -> anyhow::Result<&InstanceFolders> {
        match &self.folders {
            Ok(folders) => Ok(folders),
            Err(err) => bail!("{err}"),
        }
    }

    /// Uploads the asset, once for each input and hash.
    async fn upload(&self, input_name: &str, asset: &Asset) -> anyhow::Result<Upload> {
        let upload = cell(&self.uploads, (input_name.to_string(), asset.hash)).await;
        let uploaded = upload
            .get_or_try_init(|| async {
                debug!("Uploading {}", asset.path);
                anyhow::Ok(Upload {
                    asset_id: self.client.upload(asset).await?,
                    data: asset.data.clone(),
                })
            })
            .await;
        match uploaded {
            Ok(upload) => Ok(upload.clone()),
            Err(err) => bail!("Failed to upload asset: {err:?}"),
        }
    }

    /// Writes the tree of an FBX model. Each new image is uploaded, and the
    /// FBX too if it has new meshes, which take the ids of those Roblox made
    /// of the upload.
    async fn sync_model(
        &self,
        input_name: &str,
        asset: &Asset,
        mut tree: rbx_fbx::Tree,
        lockfile_entry: Option<&LockfileEntry>,
        lockfile: &Lockfile,
    ) -> anyhow::Result<Synced> {
        let new = model::keep_unchanged(&mut tree);
        if new.is_empty() {
            debug!(
                "{}: each of its files is unchanged, so it isn't uploaded",
                asset.path
            );
            return Ok(Synced {
                asset_ref: self
                    .folders()?
                    .write_model(input_name, &asset.path, &tree, Vec::new())
                    .await?,
                lockfile_entry: None,
                images: Vec::new(),
            });
        }

        // A model that's refused keeps the entries of the images it had
        // uploaded, as one that fails after uploading does.
        let refuse = |err: anyhow::Error| {
            let entries: Vec<_> = model::image_hashes(&tree, &new)
                .into_iter()
                .filter_map(|hash| Some((hash, lockfile.get(input_name, &hash)?.clone())))
                .collect();
            let err = err.context(format!("{} can't be synced to the cloud", asset.path));
            if entries.is_empty() {
                err
            } else {
                err.context(Uploaded { entries })
            }
        };
        let images = model::new_images(&tree, &new).map_err(refuse)?;
        let meshes = model::new_meshes(&tree, &new, &asset.data).map_err(refuse)?;
        let upload = if meshes.is_empty() || lockfile_entry.is_some() {
            None
        } else {
            let mut asset = asset.clone();
            asset.data = model::upload_data(&asset.data, &tree, &meshes)
                .map_err(refuse)?
                .into();
            Some(asset)
        };
        let new_files = NewFiles {
            tree,
            images,
            meshes,
            upload,
        };

        let mut kept = Kept::default();
        let synced = self
            .sync_new_files(
                input_name,
                asset,
                new_files,
                lockfile_entry,
                lockfile,
                &mut kept,
            )
            .await;
        match synced {
            Ok(asset_ref) => Ok(Synced {
                asset_ref,
                lockfile_entry: kept.model,
                images: kept.images,
            }),
            Err(err) => {
                let mut entries = kept.images;
                entries.extend(kept.model.map(|entry| (asset.hash, entry)));
                if entries.is_empty() {
                    Err(err)
                } else {
                    Err(err.context(Uploaded { entries }))
                }
            }
        }
    }

    /// Uploads the new images and, if there are new meshes, the FBX, and
    /// writes the model. What's uploaded or found in the lockfile is put in
    /// `kept` as soon as it is, for an error that comes after.
    async fn sync_new_files(
        &self,
        input_name: &str,
        asset: &Asset,
        new_files: NewFiles,
        lockfile_entry: Option<&LockfileEntry>,
        lockfile: &Lockfile,
        kept: &mut Kept,
    ) -> anyhow::Result<AssetRef> {
        let NewFiles {
            mut tree,
            images,
            meshes,
            upload,
        } = new_files;

        let ids = self
            .upload_images(input_name, &tree, &images, lockfile, &mut kept.images)
            .await?;
        model::apply_image_ids(&mut tree, &images, &ids)?;

        if meshes.is_empty() {
            debug!("{}: it has no new meshes, so it isn't uploaded", asset.path);
            return self
                .folders()?
                .write_model(input_name, &asset.path, &tree, Vec::new())
                .await;
        }

        let (entry, uploaded) = match (lockfile_entry, upload) {
            (Some(entry), _) => (entry.clone(), None),
            (None, Some(upload)) => {
                let upload = self.upload(input_name, &upload).await?;
                (LockfileEntry::new_model(upload.asset_id), Some(upload.data))
            }
            (None, None) => bail!("{} has nothing to upload", asset.path),
        };
        let entry = kept.model.insert(entry);
        self.apply_roblox_model(input_name, asset, tree, &meshes, entry, uploaded.as_ref())
            .await
    }

    /// Uploads each of the images, one upload for the images that have the
    /// same bytes, unless the lockfile has one, and gives the id of each by
    /// its hash. Each id's entry is put in `entries`.
    async fn upload_images(
        &self,
        input_name: &str,
        tree: &rbx_fbx::Tree,
        images: &[model::NewImage],
        lockfile: &Lockfile,
        entries: &mut Vec<(Hash, LockfileEntry)>,
    ) -> anyhow::Result<HashMap<Hash, u64>> {
        let mut ids = HashMap::new();
        for image in images {
            if ids.contains_key(&image.hash) {
                continue;
            }
            let entry = match lockfile.get(input_name, &image.hash) {
                Some(entry) => entry.clone(),
                None => {
                    let bytes = tree.files()[image.file].bytes.clone();
                    let mut asset =
                        Asset::new(RelativePathBuf::from(&image.name), Bytes::from(bytes))?;
                    if self.bleed.get(input_name).copied().unwrap_or(true) {
                        asset = tokio::task::spawn_blocking(move || {
                            asset.bleed_alpha().map(|()| asset)
                        })
                        .await?
                        .with_context(|| format!("Failed to process the image {}", image.name))?;
                    }
                    LockfileEntry::new(self.upload(input_name, &asset).await?.asset_id)
                }
            };
            ids.insert(image.hash, entry.asset_id);
            entries.push((image.hash, entry));
        }
        Ok(ids)
    }

    /// Gives the new meshes those Roblox made of the uploaded FBX, from the
    /// lockfile's entry of it or else Roblox's model, which are then put in the
    /// entry, and writes the tree. `uploaded` is the bytes that were uploaded,
    /// if that was this sync.
    async fn apply_roblox_model(
        &self,
        input_name: &str,
        asset: &Asset,
        mut tree: rbx_fbx::Tree,
        meshes: &[model::NewMesh],
        lockfile_entry: &mut LockfileEntry,
        uploaded: Option<&Bytes>,
    ) -> anyhow::Result<AssetRef> {
        let folders = self.folders()?;

        if !model::has_every_part(meshes, &lockfile_entry.parts) {
            let asset_id = lockfile_entry.asset_id;
            let download = cell(&self.downloads, asset_id).await;
            let parts = download
                .get_or_try_init(|| async {
                    info!(
                        "Downloading what Roblox made of {} ({asset_id})",
                        asset.path
                    );
                    let data = if let Ok(test) = env::var("ASPHALT_TEST") {
                        // "sideways" is a Roblox that the rewrite doesn't suit.
                        match uploaded {
                            _ if test == "sideways" => stand_in_roblox_model(asset, &asset.data)?,
                            Some(uploaded) => stand_in_roblox_model(asset, uploaded)?,
                            None => {
                                let uploaded = model::upload_data(&asset.data, &tree, meshes)?;
                                stand_in_roblox_model(asset, &uploaded)?
                            }
                        }
                    } else {
                        self.client.download(asset_id).await?
                    };
                    model::match_roblox_parts(meshes, &model::read_roblox_model(&data)?)
                })
                .await?;
            lockfile_entry.parts = parts.clone();
        }

        // Meshes that are wrong stay in the lockfile, so the next sync fails
        // on them too, rather than upload the same again.
        model::check_shapes(meshes, &lockfile_entry.parts)?;
        model::apply_roblox_parts(&mut tree, meshes, &lockfile_entry.parts)?;
        folders
            .write_model(input_name, &asset.path, &tree, Vec::new())
            .await
    }
}

/// Stands in for Roblox's model of the FBX uploaded as `uploaded` in tests, by
/// what was measured of its import: a MeshPart for each mesh, named after its
/// node, whose mesh is the file's geometry turned half a turn about its Y, in
/// centimetres. Only its size shows in the model: rbx-fbx's with the
/// geometry's Y and Z swapped.
fn stand_in_roblox_model(asset: &Asset, uploaded: &[u8]) -> anyhow::Result<Bytes> {
    let tree = model::build(uploaded, &asset.beside, "model")?;
    let mut roblox = WeakDom::new(InstanceBuilder::new("DataModel"));
    let root = roblox.insert(roblox.root_ref(), InstanceBuilder::new("Model"));
    for file in tree.files() {
        if model::extension(file) != "mesh" {
            continue;
        }
        let part = tree
            .dom()
            .get_by_ref(file.instance)
            .context("Failed to get a part")?;
        let mut stand_in = InstanceBuilder::new("MeshPart")
            .with_name(file.node.as_str())
            .with_property(
                "MeshContent",
                Content::from_uri(format!(
                    "rbxassetid://{}",
                    Hash::new_from_bytes(&file.bytes).as_u64()
                )),
            );
        if let Some(Variant::Vector3(size)) = part.properties.get(&"Size".into()) {
            stand_in = stand_in.with_property(
                "InitialSize",
                Vector3::new(size.x * 100.0, size.z * 100.0, size.y * 100.0),
            );
        }
        roblox.insert(root, stand_in);
    }
    let mut data = Vec::new();
    rbx_binary::to_writer(&mut data, &roblox, &[root])?;
    Ok(data.into())
}
