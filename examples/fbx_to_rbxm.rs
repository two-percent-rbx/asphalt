//! Converts an FBX animation into a KeyframeSequence the way `asphalt sync`
//! does, without uploading it, to check a conversion offline:
//!
//! ```text
//! cargo run --release --example fbx_to_rbxm -- <in.fbx> <out.rbxm>
//! ```
//!
//! An output ending in `.rbxmx` is written as XML instead. The sequence is
//! named after the input file, as in a sync.

use std::path::Path;

use anyhow::{Context, bail};

#[allow(dead_code)]
#[path = "../src/util/fbx_animation/mod.rs"]
mod fbx_animation;

fn main() -> anyhow::Result<()> {
    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Warn)
        .format_timestamp(None)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let [input, output] = args.as_slice() else {
        bail!("usage: fbx_to_rbxm <in.fbx> <out.rbxm|out.rbxmx>");
    };

    let name = Path::new(input)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("Input has no file name")?;
    let data = std::fs::read(input).with_context(|| format!("Failed to read {input}"))?;
    let rbxm = fbx_animation::fbx_to_keyframe_sequence(&data, name)
        .with_context(|| format!("Failed to convert {input}"))?;

    let bytes = if output.ends_with(".rbxmx") {
        let dom = rbx_binary::from_reader(rbxm.as_slice())
            .context("Failed to read the converted KeyframeSequence")?;
        let mut xml = Vec::new();
        rbx_xml::to_writer_default(&mut xml, &dom, dom.root().children())
            .context("Failed to write the KeyframeSequence as XML")?;
        xml
    } else {
        rbxm
    };
    std::fs::write(output, bytes).with_context(|| format!("Failed to write {output}"))?;
    Ok(())
}
