# Asphalt

Asphalt is a command line tool used to upload assets to Roblox and easily reference them in code.
It's a modern alternative to [Tarmac](https://github.com/Roblox/Tarmac).

The documentation below is associated with the current commit on main. To view documentation for a specific release, go to the Tags page and view the README for that tag.

## Features

-   Syncs your images, sounds, videos, animations, and models to Roblox! See the [supported asset types](#supported-asset-types)
-   Generates Luau or TypeScript code so you can use them in your game
-   Can target Roblox users or groups
-   Processes SVGs into PNGs and alpha bleeds images for crisp edges
-   Allows defining assets you already uploaded

## Installation

### [Mise](https://mise.jdx.dev)

```bash
mise use ubi:jacktabscode/asphalt
```

### [Cargo](https://crates.io/crates/asphalt) (build from source)

```bash
cargo install asphalt
```

<details>
<summary>View other installation options</summary>

### [Pesde](https://github.com/pesde-pkg/pesde)

```bash
pesde add --dev pesde/asphalt --target lune
```

### [Rokit](https://github.com/rojo-rbx/rokit)

```bash
rokit add jacktabscode/asphalt
```

### [Homebrew](https://brew.sh) (macOS/Linux)

```bash
brew tap jacktabscode/tap
brew install asphalt
```

[Asphalt cannot be installed with Foreman.](https://github.com/Roblox/foreman/issues/97)

</details>

## Commands

### `asphalt sync`

Syncs all of your assets defined in your inputs.

There are three targets you can use to sync assets:

-   `cloud`: Uploads your assets to Roblox. This will generate a `asphalt.lock.toml` file which you should commit to source control. This is the default target.

-   `debug`: Syncs assets to an `.asphalt-debug` folder in the current directory. You can use this option see how Asphalt will process your files.

-   `local`: Tests every asset in Studio before you upload it, without uploading anything or needing an API key. It writes your animations and models as `.rbxm` files in a folder module for Rojo to sync into your game, and copies your images, sounds, videos and meshes into the content folder of each installed Studio. See [Local sync](#local-sync).

```bash
asphalt sync # Equivalent to cloud
asphalt sync debug
asphalt sync local
asphalt sync local --watch
```

You can also perform a dry run to verify which assets will be synced. This exits with a non-zero status code if any asset hashes have changed. You can use this for CI checks to ensure that your assets are up-to-date.

```bash
asphalt sync cloud --dry-run
```

### `asphalt migrate-lockfile`

Will migrate your lockfile to the newest format, if there is one. See `asphalt migrate-lockfile --help` for more information.

### `asphalt upload`

Uploads a single asset to Roblox. See `asphalt upload --help` for more information.

## Configuration

Asphalt is configured with a project file called `asphalt.toml`. It is required for the program to run.

<details>
<summary>See an example</summary>

```toml
#:schema https://raw.githubusercontent.com/jackTabsCode/asphalt/refs/heads/main/schema.json

[creator]
type = "user"
id = 9670971

[codegen]
typescript = true
style = "flat"

[inputs.assets]
path = "assets/**/*"
output_path = "src/shared"

[inputs.assets.web]
"some_sound_on_roblox.ogg" = { id = 123456789 }
"some_image_on_roblox.png" = { id = 987654321 }
```

</details>

### Format

-   `creator`: [Creator](#creator)
	-   The Roblox creator to upload the assets under.
-   `codegen`: [Codegen](#codegen) (optional)
	-   Code generation options.
-	`inputs`: map<string, [Input](#input)>
	-   A map of input names to input configurations.

#### Creator

-	`type`: "user" or "group"
-	`id`: number

#### Codegen

-   `typescript`: boolean (optional)
    -   Generate a TypeScript definition file.
-   `style`: "flat" | "nested" (optional)
    -   The code generation style to use. Defaults to `flat`, which lets you index assets as if they were paths. You may consider using `nested` if you are not a TypeScript user as Luau does not support template literal types.
-   `strip_extensions`: boolean (optional)
    -   Whether to strip the file extension. Defaults to `false` for the same reason described above.
-   `content`: boolean (optional)
    -   Whether to output `Content` instead of `string`s. Defaults to `false`.

#### Input
-	`path`: glob
	-	A glob pattern to match files to upload.
-	`output_path`: string
	-	The directory path to output the generated code.
-	`output_basename`: string
	-	The filename of the generated files. Defaults to the input's name. `asphalt sync local` writes a folder module of this name instead. See [Local sync](#local-sync).
-	`web`: map<string, [WebAsset](#webasset)>
	-	A map of paths relative to the input path to existing assets on Roblox.
- 	`bleed`: boolean (optional)
	- 	Whether to alpha bleed images. Defaults to `true`. Keep in mind that changing this setting won't invalidate your lockfile or reupload your images.
-	`fbx_animations`: glob (optional)
	-	A glob pattern, matched like `path`, for the FBX files in this input that are animations. Asphalt converts each into a KeyframeSequence and uploads it as an animation. See [FBX animations](#fbx-animations). Other FBX files are built into models. See [FBX models](#fbx-models).
-	`instance_models`: glob (optional)
	-	A glob pattern, matched like `path`, for the Roblox models (`.rbxm` and `.rbxmx`) in this input that are already Roblox-hosted and used as instances. Both `sync local` and `sync cloud` write each to the folder module and never upload it. See [Instance models](#instance-models).

#### WebAsset

-   `id`: number

## Authentication

You can specify your API key this using the `--api-key` argument, or the `ASPHALT_API_KEY` environment variable.

You can get one from the [Creator Dashboard](https://create.roblox.com/dashboard/credentials).

The following permissions are required:
- `asset:read`
- `asset:write`

Make sure that you select an appropriate IP and that your API key is under the Creator (user, or group) that you've defined in `asphalt.toml`.

## Supported Asset Types

- Images (.png, .jpg, .bmp, .tga, .svg)
	- SVGs are supported by Asphalt by converting them to PNGs. If an SVG uses the `currentColor` fill, it will be converted to white so that it can be colored on Roblox.
- Audio (.mp3, .ogg, .wav, .flac)
- Videos (.mp4, .mov)
	- When uploading videos, you must provide the `--expected-price` argument, which is the price you expect to be charged for the video. See the [Roblox documentation on Videos](https://create.roblox.com/docs/en-us/ui/video-frames#upload-videos) for more details.
- Animations (.rbxm, .rbxmx)
	- Asphalt detects animations by looking to see if the saved class is a KeyframeSequence or a CurveAnimation. If it isn't, Asphalt will assume it is a Model.
- Roblox Models (.rbxm, .rbxmx)
	- Uploaded as Model assets by `cloud`, unless they match an input's `instance_models`. See [Instance models](#instance-models).
- 3D Models (.fbx, .gltf, .glb)
	- Roblox does not offer control over the import settings through the web API. As such, this is not a route most should take. You should instead use the [3D Importer](https://create.roblox.com/docs/art/modeling/3d-importer) to upload these assets, then either sync them with Rojo or save them as Roblox model files.
- FBX animations (.fbx), in an input's `fbx_animations`
	- Converted into KeyframeSequences. See [FBX animations](#fbx-animations).
- FBX models (.fbx), outside an input's `fbx_animations`
	- Built into Model instances of MeshParts and joints. See [FBX models](#fbx-models).

## FBX animations

An FBX file matched by an input's `fbx_animations` is converted into a KeyframeSequence, then synced like any other animation.

```toml
[inputs.assets]
path = "assets/**/*"
output_path = "src/shared"
fbx_animations = "assets/animations/**/*.fbx"
```

The conversion is done by the [rbx-fbx](https://github.com/two-percent-rbx/rbx-fbx) crate. Its [`docs/conversion.md`](https://github.com/two-percent-rbx/rbx-fbx/blob/main/docs/conversion.md) is the spec: how the bones must be built, that frame 0 is the rest, which bones are animated, how keys are fitted, the clip settings read from custom properties (`roblox_looped`, `roblox_priority`, `roblox_held`, `roblox_nlerp`), and what is an error.

The lockfile keys an FBX animation by the KeyframeSequence it converts to, not by the FBX, so a change in how it converts uploads it again. The conversion gives the same bytes every time.

## FBX models

An FBX file outside an input's `fbx_animations` is built into a Model by [rbx-fbx](https://github.com/two-percent-rbx/rbx-fbx): a MeshPart for each mesh, a Motor6D for each bone that carries one, a Weld for each mesh hanging from another, an Attachment for each empty, and custom properties as properties and attributes. Its [`docs/conversion.md`](https://github.com/two-percent-rbx/rbx-fbx/blob/main/docs/conversion.md) (Models) is the spec. The model is named after its file and written as `<stem>.rbxm` in the input's folder module, as `local` writes any instance, so `assets/models/watch.fbx` is `models.watch :: Model` in the generated code. Both `local` and `cloud` write it, so the game reads the same Model either way.

An FBX that rbx-fbx exported from a Roblox model (`rbx-fbx export`) has marks on its nodes: `roblox_class`, `roblox_id`, `roblox_parent` and others, which Blender shows and keeps as custom properties. It's built back into the instance tree it was exported from, of any classes, by [`docs/mapping.md`](https://github.com/two-percent-rbx/rbx-fbx/blob/main/docs/mapping.md) instead. A mesh that hasn't changed since the export keeps its asset id, and only the new ones are taken from the upload, each matched to Roblox's by its name in the FBX, so two new ones can't share a name. An FBX with no new mesh isn't uploaded. Meshes can only be [skinned](#skinned-meshes) in an FBX with marks. Without them, one with a skinned mesh isn't built.

- `local` writes each part's mesh, as a `.mesh` file named by its hash, into Studio's content folder, and the part's `MeshContent` is its `rbxasset://` path. The mesh files are cleaned up as the other content files are. Without the content folder, the parts take the meshes Roblox made of an upload, if the lockfile has them, and the model is otherwise left out.
- `cloud` uploads the FBX as a Model, [its meshes turned](#the-uploaded-meshes) so that Roblox makes the ones rbx-fbx does, and downloads what Roblox made of it from the asset delivery API, retrying for two minutes while moderation runs or a request fails, and waiting out rate limits. The API key is sent only to the delivery API, whose redirects aren't followed, and needs legacy-asset manage, on top of what uploads need. Each part takes the `MeshId` and `InitialSize` of Roblox's MeshPart of the same name; the `InitialSize` is in the FBX's units, as Roblox keeps them. The lockfile keeps those under the FBX's entry, `parts`, so a sync doesn't download them again. Each `InitialSize` has to be its part's size times one factor for the whole model. If one isn't, the mesh would show turned or squashed, so the sync fails for that file and names the parts. It isn't uploaded again until the FBX changes or its entry is deleted from the lockfile. The entry's `rewrite` says how the FBX was [rewritten](#the-uploaded-meshes) for its upload. One without it, or with an older one, was uploaded by an older Asphalt with its meshes turned, and counts as not uploaded: `cloud` uploads the FBX again and replaces the entry, and `local` doesn't use its meshes. An FBX whose model can't be written after its upload still has its id kept in the lockfile. FBX models with the same bytes in one input are uploaded and downloaded once, and each is written at its own path.
- `cloud --dry-run` lists each FBX model and whether it would be uploaded, uploaded again or downloaded, without downloading, and each image it would upload. It fails for one that can't be uploaded, or whose meshes in the lockfile aren't the shape of its parts.

The images of a model, embedded in the FBX or beside it (or in its `<stem>.fbm` folder), are read with it. An image rbx-fbx reads unchanged from an uploaded asset keeps its `rbxassetid://`. A new or changed one is uploaded by `cloud` as an image, as the files of `images` are, with the input's `bleed`, named `<model>.<instance>.<property>.<extension>`, and its id is kept in the lockfile by the hash of its bytes, so it isn't uploaded again, and an image the model uses twice is uploaded once. A model with new images and no new meshes doesn't upload the FBX. `local` writes a new image to Studio's content folder, or else takes the id the lockfile has for it. Only PNG, JPEG, BMP and TGA images can be uploaded.

An FBX rbx-fbx can't build, such as a clip left out of `fbx_animations`, is warned about and keeps its uploaded id. `cloud` writes the folder module only for an input with FBX models or instance models, and the single file `<output_basename>.luau` otherwise. After a sync in which an asset failed, `cloud` also keeps an input's folder module when it has a `.asphalt-local` manifest, with its stale files, as `local` does, rather than delete it. Like `local`, `cloud` refuses a folder module with a link anywhere from `output_path` down.

### The uploaded meshes

Roblox doesn't give a mesh its part's axes, as rbx-fbx does: it keeps the geometry as the FBX has it, given half a turn about its Y, and puts the object's rotation in the part's CFrame, which Asphalt doesn't use. So `cloud` turns each geometry's vertices, normals and tangents ahead of that before it uploads the FBX. The asset it uploads looks jumbled as a whole, as only its meshes are used. The lockfile still keys the model by the file on disk.

That was measured on Blender's default export (-Z forward, Y up). An object that's turned, or scaled unevenly, is uploaded as if it weren't, with that baked into its geometry, so it needs nothing done in Blender. What can't be uploaded the right way up fails the sync, with what to change: other export axes, a mesh mirrored by its scale, a mesh hanging from a bone or empty that's scaled unevenly, meshes that share their geometry but not their proportions, pivots and geometric transforms, animation on a mesh or what it hangs from, and a `BindPose` in a file that's posed or has turned meshes.

### Skinned meshes

Roblox makes something else of an FBX in which a mesh is skinned, bent by its bones by weights. It takes the whole scene to its own axes, so each mesh, with a skin or without, comes out turned as its object is in the file. That's the mesh rbx-fbx makes, so `cloud` leaves the vertices as they are. It only gives the bones half a turn about their own Y, where rbx-fbx's bones differ from Roblox's, and sets an object without a skin that's turned or scaled unevenly as [above](#the-uploaded-meshes). Before it uploads the FBX, it reads the meshes back from what it's about to send, and refuses the model unless Roblox should make the ones rbx-fbx does.

That was measured on one upload, of a model whose objects and bones were all turned the same way. So `cloud` checks: it downloads each new mesh Roblox made of such an FBX, with the same API key, and compares its vertices, their weights and where its bones are bound with rbx-fbx's mesh, the one `local` writes. If one differs, or can't be downloaded, the sync fails for that model alone and says how. The model isn't written, and the FBX isn't uploaded again until it changes or its entry is deleted from the lockfile. Each sync checks again until the check passes, and then the lockfile keeps the meshes.

These fail the sync before anything is uploaded, on top of what fails for any mesh. `local` can still build them:

- A skinned mesh whose object is turned: apply its rotation in Blender. A plain mesh can be turned, also beside skinned ones.
- A bone or a mesh that isn't where its skin is bound, as in a file exported posed: export it at rest.
- Animation on a skinned mesh, or on a bone one is skinned to.

A new mesh with a face's poses (FACS) is uploaded with a warning, as Roblox's mesh may not have them.

## Instance models

A Roblox model whose meshes are already hosted on Roblox, saved from Studio as an `.rbxm` or `.rbxmx`, is wanted as an instance, not as an uploaded id. An input's `instance_models` is a glob, matched like `path`, and every Roblox model matching it is handled the same by `local` and `cloud`:

- It's written as `<stem>.rbxm` to the input's folder module, as `local` writes any instance, with its one root instance renamed to `<stem>`. `assets/models/cinder.rbxm` is `models.cinder :: Model` in the generated code.
- It's never uploaded, and has no entry in the lockfile; an entry its bytes had before is dropped from the lockfile by `cloud`, unless a byte-identical model outside the glob in the same input still uses it.
- `cloud` writes the folder module for an input with any, as it does for one with [FBX models](#fbx-models).

```toml
[inputs.assets]
path = "assets/**/*"
output_path = "src/shared"
instance_models = "assets/models/*.rbxm"
```

Without `instance_models`, a Roblox model is written by `local` and uploaded by `cloud`, as before. A model outside the glob still is. A file that matches the glob and isn't a Roblox model, such as an animation or an FBX, is an error, and fails the sync. In `cloud --dry-run`, an instance model is reported, but isn't counted as an asset that would be synced. The folder module's rules, such as links and `.asphalt-local`, are those of [Local sync](#local-sync).

## Local sync

`asphalt sync local` lets a game use all its assets in Studio before they're uploaded. It needs no API key, uploads nothing and doesn't change `asphalt.lock.toml`.

Every asset that can be an instance is processed as `cloud` would process it, then written as a binary `.rbxm` to the input's folder module, in folders that mirror the input's paths. These are animations (`.rbxm` and `.rbxmx` KeyframeSequences and CurveAnimations, and [FBX animations](#fbx-animations), converted) and Roblox models (`.rbxm` and `.rbxmx`, which `cloud` also writes when they match `instance_models`). Each file is named `<stem>.rbxm`, and its one root instance is renamed to `<stem>`, so Rojo serves `assets/animations/run.fbx` as `animations/run`. A model must have exactly one root instance. A file is only written when its bytes change, so Rojo doesn't resend everything on each run.

The folder module is `<output_path>/<output_basename>/`: the generated code is its `init.luau` (and `index.d.ts` with `codegen.typescript`), and the instances are its children. For an input named `assets` with `output_path = "src/shared"`:

```
src/shared/assets/init.luau
src/shared/assets/animations/run.rbxm
src/shared/assets/models/hero.rbxm
src/shared/assets/.asphalt-local
```

Rojo turns that into one ModuleScript `assets` with `animations/run` and `models/hero` under it, and `require("./assets")` from a sibling reads it as before. `cloud` writes a single file, `<output_basename>.luau`, unless the input has [FBX models](#fbx-models) or [instance models](#instance-models), so the two layouts can't both exist, as Rojo would see two instances named `assets`: `local` deletes a `<output_basename>.luau` and `<output_basename>.d.ts` that Asphalt generated, and `cloud` deletes the folder module as far as Asphalt wrote it, which is the files in `.asphalt-local`, the manifest, `init.luau` and `index.d.ts`, then the folders that leaves empty. Asphalt knows its generated files by their first line. A file it didn't write is never deleted or overwritten: it's left in place with a warning, and so is a folder module that still holds one.

Asphalt lists the instance files it writes in the folder's `.asphalt-local`, a JSON file with no extension, so Rojo doesn't sync it into the game. Each file is listed before it's written, so the files of a sync that stops part way, on an error or Ctrl+C, are still Asphalt's. A listed file whose input file is gone is deleted, along with the folders that leaves empty. Files it didn't write are never deleted or overwritten: it refuses to replace one that's in the way (an `init.luau` that isn't generated code too), and refuses a folder that holds `.rbxm` files but no `.asphalt-local`, so choose another `output_basename` if one is taken. `output_basename` can't be `init`, as the folder `init` isn't the module of its `output_path`. Asphalt deletes a stale `<output_basename>.luau` it generated as soon as it has claimed the folder, so Rojo never sees both when a sync stops early. Nothing outside the folder is written or deleted: a `.asphalt-local` that lists anything but plain `/`-separated paths to `.rbxm` files inside the folder is refused whole, as a corrupt one is, and Asphalt won't write or delete through a symbolic link or junction in the folder, or write or delete a file whose real path is outside it.

The folder can't be the project directory, hold any input's `output_path`, overlap any input's `path` (so `cloud` never uploads what `local` writes), or overlap another input's folder, so no two inputs can share an `output_path` and `output_basename`. Paths are compared ignoring case.

The generated code reads those instances off `script` (through a local for their folder, below), typed `KeyframeSequence`, `CurveAnimation`, `Model`, `Folder` or `Instance` by the root's class, under the same keys as `cloud`. A name that isn't a Luau identifier is indexed with brackets: `animations["run-fast"]`. The instances are children of the module, so they're there when it loads. A name that is also a member of an Instance, like `Name` or `Parent`, reads that member and not the child. Assets that can't be instances (sounds, images, videos, meshes) are processed as `cloud` processes them (SVGs become PNGs, and alpha bleeding applies), then copied into the project's own folder in the content folder of each installed Studio, named `.asphalt-<project>-<hash of its path>`. Each file is named by its hash, so a changed file is a new file and one that hasn't changed isn't written again. Studio loads them as `rbxasset://` paths. The folder has the same `.asphalt-local` manifest, with the same rules, as an instance folder: Asphalt deletes only the files it listed that no input file wrote this run, refuses a folder that holds files but no manifest, and won't write or delete through a link or outside the folder.

With `codegen.typescript`, the definitions are `index.d.ts` in the folder module, the file `init.luau` pairs with, rather than `<output_basename>.d.ts`.

Studio has to be installed, as Asphalt finds its content folder from the install. Each Studio version reads only its own content folder, and the one that's open isn't always the one the launcher registered, so Asphalt writes to all of them: on Windows the Studio the launcher registered (`clientExe` under `HKCU\Software\Roblox Corporation\Environments\roblox-studio`), the one `roblox_install` finds, and every other in the version folders beside those. A folder without Studio in it, like the player's, is skipped. It logs which folders it uses. One that can't be written to is left out with a warning, unless it's the only one. A Studio update installs into a new version folder, which has no content files until `sync local` runs again; `--watch` checks for one every few seconds and syncs again. Set `ASPHALT_CONTENT_PATH` to use another content folder, as tests do, or several, separated as in `PATH`. If no folder can be found, `local` warns, still writes the instances, and keeps those assets' ids from the lockfile as before. One that hasn't been uploaded is then left out of the generated code, with a warning.

Rojo puts the instances in the game in Studio, and a KeyframeSequence only plays there. The generated code has no `RunService` check and no fallback to an id: an instance is read off `script`, and a file in the content folder is its `rbxasset://` path, which loads in Studio and nowhere else. `local` is for development, so run `cloud` before publishing, which writes the ids in their place. The lockfile is left as it was, and isn't read for instances or content files; it's read only when Studio's content folder can't be found, for the ids of the assets that would have gone there.

Each folder of instances directly in the module gets one local at the top, `local animations = script.animations`, and its instances are read from it: `animations.run`. A folder whose name isn't a Luau identifier, is a keyword, is `script`, `game` or `Content`, or is the name of the module's table gets no local, and its instances are read off `script` in full: `script["end"].run`. Names below the local that aren't identifiers are indexed with brackets.

```toml
[codegen]
style = "nested"
strip_extensions = true

[inputs.assets]
path = "assets/**/*"
output_path = "src/shared/assets"
fbx_animations = "assets/animations/**/*.fbx"
```

```luau
-- src/shared/assets/assets/init.luau, generated by `asphalt sync local`
local animations = script.animations

local assets = {
	animations = {
		run = animations.run :: KeyframeSequence,
		walk = animations.walk :: KeyframeSequence,
	},
	sounds = {
		jump = "rbxasset://.asphalt-game-1a2b3c4d/9f2c.ogg",
		land = "rbxasset://.asphalt-game-1a2b3c4d/77ab.ogg",
	},
}
```

Run `cloud` again before publishing: it uploads what's new and writes ids in place of the instances.

`asphalt sync local --watch` syncs again whenever a file an input matches, `asphalt.toml` or `asphalt.lock.toml` changes, so a dev script can start it once in the background, and, when Studio's content folder can't be found, ids from a `cloud` sync show up. It also syncs again when Studio updates. It watches each input's folder, and the project directory without its subfolders, so folders like `node_modules` aren't watched. An input folder made after the watch starts is picked up when it's created at the project's top level; restart the watch for one made deeper.

## Code Generation

The formatting of code generation (such as spaces, tabs, width, and semicolons) is not guaranteed by Asphalt and may change between releases without being noted as a breaking change.

Therefore, it is recommended to add Asphalt's generated files to your linter/formatter's "ignore" list. Here are instructions for the most commonly used tools:

- [Stylua](https://github.com/JohnnyMorganz/StyLua?tab=readme-ov-file#glob-filtering)
- [Biome](https://biomejs.dev/guides/configure-biome/#ignore-files)
- [ESLint](https://eslint.org/docs/latest/use/configure/ignore)

## Attributions

Thank you to [Tarmac](https://github.com/Roblox/tarmac) for the alpha bleeding implementation, which was used in this project.
