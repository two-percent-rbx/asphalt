use crate::glob::Glob;
use anyhow::Context;
use clap::ValueEnum;
use fs_err::tokio as fs;
use relative_path::RelativePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use std::{collections::HashMap, path::PathBuf};

#[derive(Debug, Deserialize, Clone, JsonSchema)]
pub struct Config {
    pub creator: Creator,

    #[serde(default)]
    pub codegen: Codegen,

    /// A map of input names to input configurations
    pub inputs: HashMap<String, Input>,

    #[serde(skip)]
    pub project_dir: PathBuf,
}

pub type InputMap = HashMap<String, Input>;

pub const FILE_NAME: &str = "asphalt.toml";

impl Config {
    pub async fn read_from(project_dir: PathBuf) -> anyhow::Result<Config> {
        let config_path = project_dir.join(FILE_NAME);
        let config_str = fs::read_to_string(&config_path)
            .await
            .context("Failed to read config file")?;

        let mut config: Config = toml::from_str(&config_str)?;
        config.project_dir = project_dir;

        Ok(config)
    }
}

/// Optional configuration for generated files and code
#[derive(Debug, Deserialize, Clone, Default, JsonSchema)]
#[serde(default)]
pub struct Codegen {
    pub style: CodegenStyle,
    /// Generate a TypeScript definition file
    pub typescript: bool,
    /// Strip the file extensions from asset keys
    pub strip_extensions: bool,
    /// Generate the Content data type instead of strings
    pub content: bool,
}

/// The type of Creator
#[derive(Debug, Deserialize, Clone, ValueEnum, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CreatorType {
    /// A personal Roblox account
    User,
    /// A Community on Roblox
    Group,
}

/// The Roblox creator to upload the assets under
#[derive(Debug, Deserialize, Clone, JsonSchema)]
pub struct Creator {
    /// The type of Creator
    #[serde(rename = "type")]
    pub ty: CreatorType,
    /// The Creator ID
    pub id: u64,
}

fn default_true() -> bool {
    true
}

/// A collection of assets
#[derive(Debug, Deserialize, Clone, JsonSchema)]
pub struct Input {
    /// A glob pattern to match files to upload
    #[schemars(with = "String")]
    #[serde(rename = "path")]
    pub include: Glob,
    /// The directory path to output the generated code
    pub output_path: PathBuf,

    /// The basename of the file to output the generated code. `asphalt sync local`, and `asphalt sync cloud` for an input with FBX models or instance models, write a folder module of this name instead, with the generated code as its `init.luau` and the animations and models as `.rbxm` files in it, mirroring their paths in the input. Asphalt lists the files it writes there in `.asphalt-local`, and deletes only those that no longer match an input file. It can't overlap any input's `path`, another input's folder, or hold an `output_path`
    pub output_basename: Option<String>,

    /// Enable alpha bleeding images. Keep in mind that changing this setting won't invalidate your lockfile or reupload your images
    #[serde(default = "default_true")]
    pub bleed: bool,

    /// A glob pattern, like `path`, for the FBX files in this input that are animations. They're converted into KeyframeSequences and uploaded as animations. Other FBX files are built into Model instances, written to the folder module by both `sync local` and `sync cloud`. One that can't be built, such as an animation left out of this pattern, is warned about and stays its uploaded id
    #[schemars(with = "Option<String>")]
    pub fbx_animations: Option<Glob>,

    /// A glob pattern, like `path`, for the Roblox models (`.rbxm` and `.rbxmx`) in this input that are already Roblox-hosted and are used as instances. Each is written to the folder module by both `sync local` and `sync cloud`, with its root instance renamed to its file's name, and is never uploaded or kept in the lockfile. Models outside this pattern are written by `sync local` and uploaded by `sync cloud`. A file matching it that isn't a Roblox model, such as an animation, is an error
    #[schemars(with = "Option<String>")]
    pub instance_models: Option<Glob>,

    /// A map of paths relative to the input path to existing assets on Roblox
    #[serde(default)]
    #[schemars(with = "HashMap<PathBuf, WebAsset>")]
    pub web: HashMap<RelativePathBuf, WebAsset>,
}

impl Input {
    /// The folder module `sync local` writes this input to, relative to the project directory.
    pub fn module_folder(&self, input_name: &str) -> PathBuf {
        self.output_path.join(self.output_basename(input_name))
    }

    /// The basename of the generated code files, and of the folder module `sync local` writes.
    pub fn output_basename<'a>(&'a self, input_name: &'a str) -> &'a str {
        self.output_basename.as_deref().unwrap_or(input_name)
    }
}

/// An asset that exists on Roblox
#[derive(Debug, Deserialize, Clone, JsonSchema)]
pub struct WebAsset {
    /// The asset ID
    pub id: u64,
}

/// The style of code to generate
#[derive(Debug, Deserialize, Default, Clone, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CodegenStyle {
    #[default]
    /// A flat table is generated with keys that look like asset paths
    Flat,
    /// A nested table is generated by separating the asset paths
    Nested,
}
