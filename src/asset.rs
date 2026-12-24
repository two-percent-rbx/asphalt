use crate::{
    config::WebAsset,
    hash::Hash,
    lockfile::LockfileEntry,
    util::{alpha_bleed::alpha_bleed, svg::svg_to_png},
};
use anyhow::{Context, bail};
use bytes::Bytes;
use image::DynamicImage;
use rbx_fbx::fbx_to_keyframe_sequence;
use relative_path::RelativePathBuf;
use resvg::usvg::fontdb::{self};
use serde::Serialize;
use std::{collections::BTreeMap, ffi::OsStr, fmt, io::Cursor, sync::Arc};

type AssetCtor = fn(&[u8]) -> anyhow::Result<AssetType>;

const SUPPORTED_EXTENSIONS: &[(&str, AssetCtor)] = &[
    ("mp3", |_| Ok(AssetType::Audio(AudioType::Mp3))),
    ("ogg", |_| Ok(AssetType::Audio(AudioType::Ogg))),
    ("flac", |_| Ok(AssetType::Audio(AudioType::Flac))),
    ("wav", |_| Ok(AssetType::Audio(AudioType::Wav))),
    ("png", |_| Ok(AssetType::Image(ImageType::Png))),
    ("svg", |_| Ok(AssetType::Image(ImageType::Png))),
    ("jpg", |_| Ok(AssetType::Image(ImageType::Jpg))),
    ("jpeg", |_| Ok(AssetType::Image(ImageType::Jpg))),
    ("bmp", |_| Ok(AssetType::Image(ImageType::Bmp))),
    ("tga", |_| Ok(AssetType::Image(ImageType::Tga))),
    ("fbx", |_| Ok(AssetType::Model(ModelType::Fbx))),
    ("gltf", |_| Ok(AssetType::Model(ModelType::GltfJson))),
    ("glb", |_| Ok(AssetType::Model(ModelType::GltfBinary))),
    ("rbxm", |data| {
        let format = RobloxModelFormat::Binary;
        if is_animation(data, &format)? {
            Ok(AssetType::Animation)
        } else {
            Ok(AssetType::Model(ModelType::Roblox))
        }
    }),
    ("rbxmx", |data| {
        let format = RobloxModelFormat::Xml;
        if is_animation(data, &format)? {
            Ok(AssetType::Animation)
        } else {
            Ok(AssetType::Model(ModelType::Roblox))
        }
    }),
    ("mp4", |_| Ok(AssetType::Video(VideoType::Mp4))),
    ("mov", |_| Ok(AssetType::Video(VideoType::Mov))),
];

pub fn is_supported_extension(ext: &OsStr) -> bool {
    SUPPORTED_EXTENSIONS.iter().any(|(e, _)| *e == ext)
}

#[derive(Clone)]
pub struct Asset {
    /// Relative to Input prefix
    pub path: RelativePathBuf,
    pub data: Bytes,
    pub ty: AssetType,
    pub ext: String,
    /// The hash before processing. For an FBX animation, the converted KeyframeSequence's
    pub hash: Hash,
    is_svg: bool,
    /// Whether it's written as an instance by both `sync local` and `sync cloud`, and never uploaded
    pub is_instance_model: bool,
    /// For an FBX model, the files it names beside it, by name, which rbx-fbx
    /// reads its images from. Set by [`Asset::set_beside`].
    pub beside: BTreeMap<String, Vec<u8>>,
}

impl Asset {
    pub fn new(path: RelativePathBuf, data: Bytes) -> anyhow::Result<Self> {
        let mut ext = path
            .extension()
            .context("File has no extension")?
            .to_string();

        let ty = SUPPORTED_EXTENSIONS
            .iter()
            .find(|(e, _)| *e == ext)
            .map(|(_, func)| func(&data))
            .context("Unknown file type")??;

        let mut is_svg = false;
        if ext == "svg" {
            ext = "png".to_string();
            is_svg = true;
        }

        let hash = Hash::new_from_bytes(&data);

        Ok(Self {
            path,
            data,
            ty,
            ext,
            hash,
            is_svg,
            is_instance_model: false,
            beside: BTreeMap::new(),
        })
    }

    /// An FBX animation, converted into a KeyframeSequence. It's hashed after
    /// the conversion, so a change to how it converts uploads it again.
    pub fn new_fbx_animation(path: RelativePathBuf, data: Bytes) -> anyhow::Result<Self> {
        let name = path.file_stem().context("File has no name")?;
        let data =
            fbx_to_keyframe_sequence(&data, name).context("Failed to convert the FBX animation")?;
        let hash = Hash::new_from_bytes(&data);

        Ok(Self {
            path,
            data: data.into(),
            ty: AssetType::Animation,
            ext: "rbxm".to_string(),
            hash,
            is_svg: false,
            is_instance_model: false,
            beside: BTreeMap::new(),
        })
    }

    /// Gives an FBX model the files it names beside it, by name, which its hash
    /// then covers, so a changed image is a changed model.
    pub fn set_beside(&mut self, beside: BTreeMap<String, Vec<u8>>) {
        if !beside.is_empty() {
            let mut hasher = blake3::Hasher::new();
            hasher.update(&self.data);
            for (name, bytes) in &beside {
                hasher.update(&(name.len() as u64).to_le_bytes());
                hasher.update(name.as_bytes());
                hasher.update(&(bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
            self.hash = Hash::from(hasher.finalize());
        }
        self.beside = beside;
    }

    /// Marks the asset as an instance model, which is written to the folder
    /// module and never uploaded. Only a Roblox model can be one.
    pub fn mark_instance_model(&mut self) -> anyhow::Result<()> {
        if !matches!(self.ty, AssetType::Model(ModelType::Roblox)) {
            bail!(
                "{} matches instance_models, but it isn't a Roblox model: only a .rbxm or .rbxmx that isn't an animation can be one",
                self.path
            );
        }
        self.is_instance_model = true;
        Ok(())
    }

    pub fn process(&mut self, font_db: Arc<fontdb::Database>, bleed: bool) -> anyhow::Result<()> {
        if self.is_svg {
            self.data = svg_to_png(&self.data, font_db)
                .context("Failed to convert to PNG")?
                .into();
        }

        if bleed {
            self.bleed_alpha()?;
        }

        Ok(())
    }

    /// Alpha bleeds an image asset, which then is a PNG. Anything else, and
    /// an image with no alpha channel, is left as it is.
    pub fn bleed_alpha(&mut self) -> anyhow::Result<()> {
        if let AssetType::Image(_) = self.ty {
            let mut image: DynamicImage = image::load_from_memory(&self.data)?;
            if !image.color().has_alpha() {
                return Ok(());
            }
            alpha_bleed(&mut image);

            let mut writer = Cursor::new(Vec::new());
            image.write_to(&mut writer, image::ImageFormat::Png)?;
            self.data = writer.into_inner().into();
            self.ty = AssetType::Image(ImageType::Png);
            self.ext = "png".to_string();
        }

        Ok(())
    }

    /// Whether the asset is an FBX that isn't an animation, which `sync local`
    /// and `sync cloud` read an instance tree from.
    pub fn is_fbx_model(&self) -> bool {
        matches!(self.ty, AssetType::Model(ModelType::Fbx))
    }

    /// Whether the asset can be written as an instance file, rather than only referenced by id.
    pub fn is_instance(&self) -> bool {
        matches!(
            self.ty,
            AssetType::Animation | AssetType::Model(ModelType::Roblox)
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub enum AssetType {
    Model(ModelType),
    Animation,
    Image(ImageType),
    Audio(AudioType),
    Video(VideoType),
}

impl AssetType {
    // https://create.roblox.com/docs/cloud/guides/usage-assets#supported-asset-types-and-limits

    pub fn asset_type(&self) -> &'static str {
        match self {
            AssetType::Model(_) => "Model",
            AssetType::Animation => "Animation",
            AssetType::Image(_) => "Image",
            AssetType::Audio(_) => "Audio",
            AssetType::Video(_) => "Video",
        }
    }

    pub fn file_type(&self) -> &'static str {
        match self {
            AssetType::Animation => "model/x-rbxm",

            AssetType::Model(ModelType::Fbx) => "model/fbx",
            AssetType::Model(ModelType::GltfJson) => "model/gltf+json",
            AssetType::Model(ModelType::GltfBinary) => "model/gltf-binary",
            AssetType::Model(ModelType::Roblox) => "model/x-rbxm",

            AssetType::Image(ImageType::Png) => "image/png",
            AssetType::Image(ImageType::Jpg) => "image/jpeg",
            AssetType::Image(ImageType::Bmp) => "image/bmp",
            AssetType::Image(ImageType::Tga) => "image/tga",

            AssetType::Audio(AudioType::Mp3) => "audio/mpeg",
            AssetType::Audio(AudioType::Ogg) => "audio/ogg",
            AssetType::Audio(AudioType::Flac) => "audio/flac",
            AssetType::Audio(AudioType::Wav) => "audio/wav",

            AssetType::Video(VideoType::Mp4) => "video/mp4",
            AssetType::Video(VideoType::Mov) => "video/mov",
        }
    }
}

impl Serialize for AssetType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.asset_type())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum AudioType {
    Mp3,
    Ogg,
    Flac,
    Wav,
}

#[derive(Debug, Clone, Copy)]
pub enum ImageType {
    Png,
    Jpg,
    Bmp,
    Tga,
}

#[derive(Debug, Clone, Copy)]
pub enum ModelType {
    Fbx,
    GltfJson,
    GltfBinary,
    Roblox,
}

#[derive(Debug, Clone, Copy)]
pub enum VideoType {
    Mp4,
    Mov,
}

pub fn is_animation(data: &[u8], format: &RobloxModelFormat) -> anyhow::Result<bool> {
    let dom = match format {
        RobloxModelFormat::Binary => rbx_binary::from_reader(data)?,
        RobloxModelFormat::Xml => rbx_xml::from_reader(data, Default::default())?,
    };

    let children = dom.root().children();

    let first_ref = *children.first().context("No children found in root")?;
    let first = dom
        .get_by_ref(first_ref)
        .context("Failed to get first child")?;

    Ok(first.class == "KeyframeSequence" || first.class == "CurveAnimation")
}

#[derive(Debug, Clone)]
pub enum RobloxModelFormat {
    Binary,
    Xml,
}

#[derive(Debug, Clone)]
pub enum AssetRef {
    Cloud(u64),
    Local(LocalInstance),
    Content(ContentFile),
}

/// An instance file written by `sync local`.
#[derive(Debug, Clone)]
pub struct LocalInstance {
    /// Relative to the input's local folder, ending in `.rbxm`
    pub path: RelativePathBuf,
    /// The Luau and TypeScript type of the file's root instance
    pub type_name: &'static str,
    /// The files in Studio's content folder that the instance reads, such as
    /// a model's meshes
    pub content_files: Vec<RelativePathBuf>,
}

/// A file `sync local` wrote to Studio's content folder.
#[derive(Debug, Clone)]
pub struct ContentFile {
    /// Relative to the project's folder in the content folder
    pub file: RelativePathBuf,
    /// The path `rbxasset://` starts from
    pub uri: String,
}

impl fmt::Display for AssetRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AssetRef::Cloud(id) => write!(f, "rbxassetid://{id}"),
            AssetRef::Content(file) => write!(f, "rbxasset://{}", file.uri),
            AssetRef::Local(instance) => write!(f, "{}", instance.path),
        }
    }
}

impl From<WebAsset> for AssetRef {
    fn from(value: WebAsset) -> Self {
        AssetRef::Cloud(value.id)
    }
}

impl From<&LockfileEntry> for AssetRef {
    fn from(value: &LockfileEntry) -> Self {
        AssetRef::Cloud(value.asset_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_files_beside_an_fbx_are_in_its_hash() {
        let fbx = include_bytes!("../tests/assets/fbx/rigged_watch.fbx");
        let asset = || Asset::new("models/watch.fbx".into(), Bytes::from_static(fbx)).unwrap();

        let mut alone = asset();
        let hash = alone.hash;
        alone.set_beside(BTreeMap::new());
        assert_eq!(alone.hash, hash);

        let mut with_image = asset();
        with_image.set_beside(BTreeMap::from([("a.png".to_string(), b"one".to_vec())]));
        assert_ne!(with_image.hash, hash);

        let mut with_other = asset();
        with_other.set_beside(BTreeMap::from([("a.png".to_string(), b"two".to_vec())]));
        assert_ne!(with_other.hash, with_image.hash);
    }

    fn encoded(format: image::ImageFormat, alpha: u8) -> Vec<u8> {
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2,
            2,
            image::Rgba([9, 8, 7, alpha]),
        ));
        let image = if format == image::ImageFormat::Jpeg {
            image::DynamicImage::ImageRgb8(image.to_rgb8())
        } else {
            image
        };
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn bleeding_an_image_with_alpha_makes_it_a_png() {
        let mut asset = Asset::new(
            "images/icon.bmp".into(),
            Bytes::from(encoded(image::ImageFormat::Bmp, 0)),
        )
        .unwrap();
        let hash = asset.hash;
        asset.bleed_alpha().unwrap();
        assert!(matches!(asset.ty, AssetType::Image(ImageType::Png)));
        assert_eq!(asset.ext, "png");
        assert_eq!(asset.hash, hash);
        assert_eq!(
            image::guess_format(&asset.data).unwrap(),
            image::ImageFormat::Png
        );
    }

    #[test]
    fn an_image_without_alpha_is_not_bled() {
        let jpeg = encoded(image::ImageFormat::Jpeg, 255);
        let mut asset = Asset::new("images/photo.jpg".into(), Bytes::from(jpeg.clone())).unwrap();
        asset.bleed_alpha().unwrap();
        assert!(matches!(asset.ty, AssetType::Image(ImageType::Jpg)));
        assert_eq!(asset.ext, "jpg");
        assert_eq!(asset.data, jpeg);
    }
}
