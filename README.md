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

-   `studio`: Syncs assets locally to Roblox Studio. This is useful for testing assets in Studio before uploading them to Roblox.

-   `debug`: Syncs assets to an `.asphalt-debug` folder in the current directory. You can use this option see how Asphalt will process your files.

```bash
asphalt sync # Equivalent to cloud
asphalt sync studio
asphalt sync debug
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
	-	The filename of the generated files. Defaults to the input's name.
-	`web`: map<string, [WebAsset](#webasset)>
	-	A map of paths relative to the input path to existing assets on Roblox.
- 	`bleed`: boolean (optional)
	- 	Whether to alpha bleed images. Defaults to `true`. Keep in mind that changing this setting won't invalidate your lockfile or reupload your images.
-	`fbx_animations`: glob (optional)
	-	A glob pattern, matched like `path`, for the FBX files in this input that are animations. Asphalt converts each into a KeyframeSequence and uploads it as an animation. See [FBX animations](#fbx-animations). Other FBX files upload as models.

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
- 3D Models (.fbx, .gltf, .glb)
	- Roblox does not offer control over the import settings through the web API. As such, this is not a route most should take. You should instead use the [3D Importer](https://create.roblox.com/docs/art/modeling/3d-importer) to upload these assets, then either sync them with Rojo or save them as Roblox model files.
- FBX animations (.fbx), in an input's `fbx_animations`
	- Converted into KeyframeSequences. See [FBX animations](#fbx-animations).

## FBX animations

An FBX file matched by an input's `fbx_animations` is converted into a KeyframeSequence by Asphalt itself, then synced like any other animation.

```toml
[inputs.assets]
path = "assets/**/*"
output_path = "src/shared"
fbx_animations = "assets/animations/**/*.fbx"
```

The conversion knows nothing about the rig. Each bone (`LimbNode`) becomes a `Pose` with the bone's name, nested as the bones are, and each pose is the bone's motion against its own rest. So the bones have to be built to the Roblox convention: named after the parts their joint moves (`LowerTorso`, `LeftUpperArm`), with each bone's rest frame its Motor6D's frame, as the Roblox Blender rig plugin builds them.

-	Only binary FBX, version 7100 to 7700, is read.
-	**Frame 0 is the rest.** The bones' rest is the pose the file was exported in, so export frames 0 to the end with the scene on frame 0 and the skeleton at rest there. The animation is frames 1 and on, up to the last key; frame 0 is never part of it.
-	**Bones without animation curves aren't animated.** They're left out, apart from a bone an animated bone below it needs in the chain, which gets an identity pose of weight 0 so a lower-priority animation shows through. An upper-body clip leaves the legs unkeyed. From Blender, export with "All Bones" off and "Simplify" above 0 (say `0.000001`), as at 0 it writes curves for every bone.
-	Every frame is sampled, and each bone's keys are fitted to those samples. A key is kept only where the clip needs it to play within 0.00005 studs and 0.0001 radians of the samples. A bone that stays within 0.000002 studs and 0.000005 radians of its rest at every frame counts as unanimated.
-	Bake the animation (Blender's "Bake Animation"), as cubic keys are read as linear.

The clip's settings come from custom properties on a root bone or the node above it (in Blender, the armature object, exported with "Custom Properties" ticked):

| Property | Type | Default |
| --- | --- | --- |
| `roblox_looped` | bool | `false` |
| `roblox_priority` | an [AnimationPriority](https://create.roblox.com/docs/reference/engine/enums/AnimationPriority), by name (a string such as `"Action2"`) or by number (`3`) | `"Action"` |
| `roblox_held` | string: bone names, comma-separated | none |
| `roblox_nlerp` | bool | absent |

A bool is `0` or `1` (or the string `"false"` or `"true"`); any other value is an error.

-	`roblox_looped` sets whether the animation loops.
-	`roblox_priority` sets the animation's priority.
-	`roblox_held` names bones to hold at their rest in every keyframe, so they stay put over lower-priority animations. A name that isn't a bone in the file is an error.
-	`roblox_nlerp` says whether the clip plays on Roblox's fast path, which blends two keys by nlerp (`1`), or on its normal path (`0`). Files exported from a KeyframeSequence carry it. When it is absent, Asphalt keys the clip for whichever of the two paths needs fewer poses.

The full contract is in the omni-forge repo, at `tools/fbx/CONVERSION.md`.

The lockfile keys an FBX animation by the KeyframeSequence it converts to, not by the FBX, so a change in how Asphalt converts it uploads it again. The conversion gives the same bytes every time.

## Code Generation

The formatting of code generation (such as spaces, tabs, width, and semicolons) is not guaranteed by Asphalt and may change between releases without being noted as a breaking change.

Therefore, it is recommended to add Asphalt's generated files to your linter/formatter's "ignore" list. Here are instructions for the most commonly used tools:

- [Stylua](https://github.com/JohnnyMorganz/StyLua?tab=readme-ov-file#glob-filtering)
- [Biome](https://biomejs.dev/guides/configure-biome/#ignore-files)
- [ESLint](https://eslint.org/docs/latest/use/configure/ignore)

## Attributions

Thank you to [Tarmac](https://github.com/Roblox/tarmac) for the alpha bleeding implementation, which was used in this project.
