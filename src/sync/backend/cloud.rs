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
/// images is uploaded as an image, and the FBX itself if it has new meshes,
/// which are given those Roblox made of the upload. It's written to the
/// input's folder module as `sync local` writes it.
pub struct Cloud {
    client: WebApiClient,
    /// Whether each input alpha bleeds its images
    bleed: HashMap<String, bool>,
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

        let lockfile_entry = self.upload(input_name, asset, lockfile_entry).await?;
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

    /// The lockfile's entry for the asset, or else a new upload's.
    async fn upload(
        &self,
        input_name: &str,
        asset: &Asset,
        lockfile_entry: Option<&LockfileEntry>,
    ) -> anyhow::Result<LockfileEntry> {
        if let Some(entry) = lockfile_entry {
            return Ok(entry.clone());
        }
        let upload = cell(&self.uploads, (input_name.to_string(), asset.hash)).await;
        let uploaded = upload
            .get_or_try_init(|| async {
                debug!("Uploading {}", asset.path);
                self.client.upload(asset).await
            })
            .await;
        match uploaded {
            Ok(id) => Ok(LockfileEntry::new(*id)),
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
        let new_files = NewFiles {
            tree,
            images,
            meshes,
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

        let entry = self.upload(input_name, asset, lockfile_entry).await?;
        kept.model = Some(entry.clone());
        let (asset_ref, entry) = self
            .apply_roblox_model(input_name, asset, tree, &meshes, entry)
            .await?;
        kept.model = Some(entry);
        Ok(asset_ref)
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
                    self.upload(input_name, &asset, None).await?
                }
            };
            ids.insert(image.hash, entry.asset_id);
            entries.push((image.hash, entry));
        }
        Ok(ids)
    }

    /// Gives the new meshes those Roblox made of the uploaded FBX, from the
    /// lockfile or else Roblox's model of it, and writes the tree. Returns the
    /// lockfile's entry of the FBX with what Roblox made of its parts.
    async fn apply_roblox_model(
        &self,
        input_name: &str,
        asset: &Asset,
        mut tree: rbx_fbx::Tree,
        meshes: &[model::NewMesh],
        mut lockfile_entry: LockfileEntry,
    ) -> anyhow::Result<(AssetRef, LockfileEntry)> {
        let folders = self.folders()?;

        if !model::has_every_part(meshes, &lockfile_entry.parts) {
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
                    let matched = model::match_roblox_parts(&tree, meshes, &roblox)?;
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

        model::apply_roblox_parts(&mut tree, meshes, &lockfile_entry.parts)?;
        let asset_ref = folders
            .write_model(input_name, &asset.path, &tree, Vec::new())
            .await?;
        Ok((asset_ref, lockfile_entry))
    }
}

/// Stands in for Roblox's model of an uploaded FBX in tests: a MeshPart for
/// each mesh of the tree, named after its node as Roblox's import names it,
/// with its part's CFrame, a made-up mesh id and its size in centimetres, as
/// Roblox keeps the file's units.
async fn stand_in_roblox_model(asset: &Asset) -> anyhow::Result<Bytes> {
    let tree = build_model(asset).await?;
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
        if let Some(Variant::Vector3(size)) = part.properties.get(&"InitialSize".into()) {
            stand_in = stand_in.with_property(
                "InitialSize",
                Vector3::new(size.x * 100.0, size.y * 100.0, size.z * 100.0),
            );
        }
        if let Some(cframe) = part.properties.get(&"CFrame".into()) {
            stand_in = stand_in.with_property("CFrame", cframe.clone());
        }
        roblox.insert(root, stand_in);
    }
    let mut data = Vec::new();
    rbx_binary::to_writer(&mut data, &roblox, &[root])?;
    Ok(data.into())
}
