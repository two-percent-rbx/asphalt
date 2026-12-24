//! Rigged models that rbx-fbx builds from FBX files, and the meshes Roblox
//! made of the same FBX when it was uploaded.

use crate::upright;
use anyhow::{Context, bail};
use rbx_dom_weak::{
    WeakDom,
    types::{Ref, Variant},
};
use rbx_fbx::Model;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// What Roblox made of one part of an uploaded FBX model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RobloxPart {
    /// The MeshId of Roblox's MeshPart
    pub mesh_id: String,
    /// The InitialSize of Roblox's MeshPart, the bounds of its mesh, which is
    /// in the FBX's units
    pub initial_size: [f32; 3],
}

/// Roblox's parts of an uploaded FBX model, by name.
pub type RobloxParts = BTreeMap<String, RobloxPart>;

/// Builds the model of an FBX, named `name`.
pub fn build(fbx: &[u8], name: &str) -> anyhow::Result<Model> {
    Ok(rbx_fbx::fbx_to_model(fbx, name)?)
}

/// The bytes to upload for an FBX that `model` was built from, whose meshes
/// Roblox makes in the axes of the model's parts.
pub fn upload_data(fbx: &[u8], model: &Model) -> anyhow::Result<Vec<u8>> {
    let parts = model.parts().iter().map(|part| part.name.as_str());
    upright::rewrite(fbx, &parts.collect())
}

/// The smallest a part is on each axis, which a mesh may be flatter than.
const MIN_PART_SIZE: f32 = 0.001;
/// How far a mesh's side may be from its part's, against the part's longest.
/// Roblox's are the same but for rounding.
const SIZE_TOLERANCE: f32 = 0.002;

/// The names of the model's parts that aren't the shape of the mesh Roblox
/// made for them, as when it lies on other axes: each mesh has to be its
/// part's size times a factor that's the same for the whole model. A part
/// Roblox has no mesh for isn't one.
pub fn misshapen_parts<'a>(model: &'a Model, parts: &RobloxParts) -> Vec<&'a str> {
    let longest = |size: [f32; 3]| size.into_iter().fold(0.0, f32::max);
    let sizes: Vec<_> = model
        .parts()
        .iter()
        .filter_map(|part| Some((part, parts.get(&part.name)?.initial_size)))
        .collect();
    // The longest sides match whichever axes they're on, so one wrong mesh
    // doesn't put the factor off.
    let mut factors: Vec<f32> = sizes
        .iter()
        .map(|(part, initial_size)| longest(*initial_size) / longest(part.size))
        .collect();
    factors.sort_by(f32::total_cmp);
    let factor = factors.get(factors.len() / 2).copied().unwrap_or_default();

    sizes
        .into_iter()
        .filter(|(part, initial_size)| {
            let tolerance = longest(part.size) * SIZE_TOLERANCE;
            let fits = |axis: usize| {
                let (own, roblox) = (part.size[axis], initial_size[axis] / factor);
                let is_flat = own <= MIN_PART_SIZE && (0.0..=own).contains(&roblox);
                is_flat || (roblox - own).abs() <= tolerance
            };
            !(factor > 0.0 && (0..3).all(fits))
        })
        .map(|(part, _)| part.name.as_str())
        .collect()
}

/// Fails if a mesh Roblox made isn't the shape of its part.
pub fn check_shapes(model: &Model, parts: &RobloxParts) -> anyhow::Result<()> {
    let misshapen = misshapen_parts(model, parts);
    if !misshapen.is_empty() {
        bail!(
            "Roblox's meshes aren't the shape of their parts, so they'd show turned or squashed: {}. It isn't uploaded again until the FBX changes or its entry is deleted from the lockfile",
            misshapen.join(", ")
        );
    }
    Ok(())
}

/// Whether `parts` has a part for each of the model's.
pub fn has_every_part(model: &Model, parts: &RobloxParts) -> bool {
    model
        .parts()
        .iter()
        .all(|part| parts.contains_key(&part.name))
}

/// Gives each of the model's parts the mesh Roblox made of it.
pub fn apply_roblox_parts(model: &mut Model, parts: &RobloxParts) -> anyhow::Result<()> {
    for index in 0..model.parts().len() {
        let name = &model.parts()[index].name;
        let part = parts
            .get(name)
            .with_context(|| format!("Roblox's model has no part {name}"))?
            .clone();
        model.set_mesh_id(index, &part.mesh_id);
        model.set_initial_size(index, part.initial_size);
    }
    Ok(())
}

/// Finds Roblox's MeshPart for each of the model's parts, by name, in what
/// Roblox made of the uploaded FBX.
pub fn match_roblox_parts(model: &Model, roblox: &WeakDom) -> anyhow::Result<RobloxParts> {
    let mut by_name = HashMap::<&str, Vec<Ref>>::new();
    for instance in roblox.descendants() {
        if instance.class == "MeshPart" {
            by_name
                .entry(instance.name.as_str())
                .or_default()
                .push(instance.referent());
        }
    }

    let mut parts = RobloxParts::new();
    let mut missing = Vec::new();

    for part in model.parts() {
        let Some(referents) = by_name.get(part.name.as_str()) else {
            missing.push(part.name.as_str());
            continue;
        };
        let [referent] = referents[..] else {
            bail!(
                "Roblox's model has {} MeshParts named {}",
                referents.len(),
                part.name
            );
        };
        let roblox_part = roblox
            .get_by_ref(referent)
            .context("Failed to get Roblox's part")?;

        let mesh_id = mesh_id(&roblox_part.properties)
            .with_context(|| format!("Roblox's part {} has no MeshId", part.name))?;
        let Some(Variant::Vector3(size)) = roblox_part.properties.get(&"InitialSize".into()) else {
            bail!("Roblox's part {} has no InitialSize", part.name);
        };

        parts.insert(
            part.name.clone(),
            RobloxPart {
                mesh_id,
                initial_size: [size.x, size.y, size.z],
            },
        );
    }

    if !missing.is_empty() {
        bail!(
            "Roblox's model has no MeshPart named {}",
            missing.join(", ")
        );
    }

    Ok(parts)
}

/// Reads a model file Roblox serves, binary or XML.
pub fn read_roblox_model(data: &[u8]) -> anyhow::Result<WeakDom> {
    if data.starts_with(b"<roblox!") {
        Ok(rbx_binary::from_reader(data).context("Failed to read Roblox's model")?)
    } else {
        Ok(rbx_xml::from_reader(
            data,
            rbx_xml::DecodeOptions::new()
                .property_behavior(rbx_xml::DecodePropertyBehavior::ReadUnknown),
        )
        .context("Failed to read Roblox's model")?)
    }
}

type Properties = rbx_dom_weak::UstrMap<Variant>;

fn mesh_id(properties: &Properties) -> Option<String> {
    let content = match properties.get(&"MeshContent".into()) {
        Some(Variant::Content(content)) => content.as_uri().map(str::to_string),
        _ => None,
    };
    let id = match properties.get(&"MeshId".into()) {
        Some(Variant::ContentId(id)) => Some(id.as_str().to_string()),
        Some(Variant::Content(content)) => content.as_uri().map(str::to_string),
        Some(Variant::String(id)) => Some(id.clone()),
        _ => None,
    };
    content.or(id).filter(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_dom_weak::{
        InstanceBuilder,
        types::{Content, Vector3},
    };

    const WATCH: &[u8] = include_bytes!("../tests/assets/fbx/rigged_watch.fbx");

    fn watch() -> Model {
        build(WATCH, "watch").unwrap()
    }

    /// The watch as Roblox's import makes it of the bytes `uploaded`: its
    /// parts named after the FBX's meshes, each with a mesh of the geometry
    /// turned half a turn about its Y, in centimetres. rbx-fbx's mesh has the
    /// geometry's Y and Z swapped, which is all its size tells of the turns.
    fn roblox_model(uploaded: &[u8]) -> WeakDom {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.insert(
            dom.root_ref(),
            InstanceBuilder::new("Model").with_name("watch"),
        );
        let model = build(uploaded, "watch").unwrap();
        for (index, part) in model.parts().iter().enumerate() {
            let [x, y, z] = part.size.map(|value| value * 100.0);
            dom.insert(
                root,
                InstanceBuilder::new("MeshPart")
                    .with_name(part.name.as_str())
                    .with_property(
                        "MeshContent",
                        Content::from_uri(format!("rbxassetid://{}", 1000 + index)),
                    )
                    .with_property("InitialSize", Vector3::new(x, z, y)),
            );
        }
        dom
    }

    /// What Roblox makes of the watch as Asphalt uploads it.
    fn uploaded_model(model: &Model) -> WeakDom {
        roblox_model(&upload_data(WATCH, model).unwrap())
    }

    #[test]
    fn matches_roblox_parts_by_name() {
        let mut model = watch();
        assert!(!model.parts().is_empty());
        let parts = match_roblox_parts(&model, &uploaded_model(&model)).unwrap();
        assert!(has_every_part(&model, &parts));
        check_shapes(&model, &parts).unwrap();

        apply_roblox_parts(&mut model, &parts).unwrap();
        for (index, part) in model.parts().iter().enumerate() {
            let instance = model.dom().get_by_ref(part.referent).unwrap();
            let Some(Variant::Content(content)) = instance.properties.get(&"MeshContent".into())
            else {
                panic!("{} has no MeshContent", part.name);
            };
            assert_eq!(
                content.as_uri(),
                Some(format!("rbxassetid://{}", 1000 + index).as_str())
            );
            let Some(Variant::Vector3(size)) = instance.properties.get(&"InitialSize".into())
            else {
                panic!("{} has no InitialSize", part.name);
            };
            for (initial, own) in [size.x, size.y, size.z].into_iter().zip(part.size) {
                assert!((initial - own * 100.0).abs() < 1e-3, "{}", part.name);
            }
        }
    }

    #[test]
    fn meshes_on_other_axes_are_misshapen() {
        let model = watch();
        let swapped = match_roblox_parts(&model, &roblox_model(WATCH)).unwrap();
        let err = check_shapes(&model, &swapped).unwrap_err().to_string();
        assert!(err.contains("WristDeviceStrap"), "{err}");

        let mut parts = match_roblox_parts(&model, &uploaded_model(&model)).unwrap();
        let name = "WristDeviceStrap";
        parts.insert(name.to_string(), swapped[name].clone());
        assert_eq!(misshapen_parts(&model, &parts), [name]);
    }

    #[test]
    fn a_mesh_of_another_scale_is_misshapen() {
        let model = watch();
        let mut parts = match_roblox_parts(&model, &uploaded_model(&model)).unwrap();
        for part in parts.values_mut() {
            part.initial_size = part.initial_size.map(|value| value * 0.01);
        }
        check_shapes(&model, &parts).unwrap();

        let name = model.parts()[0].name.as_str();
        let part = parts.get_mut(name).unwrap();
        part.initial_size = part.initial_size.map(|value| value * 1.1);
        assert_eq!(misshapen_parts(&model, &parts), [name]);
        parts.get_mut(name).unwrap().initial_size = [f32::NAN; 3];
        assert_eq!(misshapen_parts(&model, &parts), [name]);
    }

    #[test]
    fn reads_a_mesh_id_property() {
        let model = watch();
        let mut roblox = uploaded_model(&model);
        let referents: Vec<Ref> = roblox
            .descendants()
            .filter(|instance| instance.class == "MeshPart")
            .map(|instance| instance.referent())
            .collect();
        for referent in referents {
            let instance = roblox.get_by_ref_mut(referent).unwrap();
            instance.properties.remove(&"MeshContent".into());
            instance
                .properties
                .insert("MeshId".into(), Variant::ContentId("rbxassetid://7".into()));
        }
        let parts = match_roblox_parts(&model, &roblox).unwrap();
        assert!(parts.values().all(|part| part.mesh_id == "rbxassetid://7"));
    }

    #[test]
    fn refuses_a_roblox_model_without_a_part() {
        let model = watch();
        let mut roblox = uploaded_model(&model);
        let name = model.parts()[0].name.clone();
        let referent = roblox
            .descendants()
            .find(|instance| instance.name == name)
            .unwrap()
            .referent();
        roblox.destroy(referent);
        let err = match_roblox_parts(&model, &roblox).unwrap_err();
        assert!(err.to_string().contains(&name), "{err}");
    }

    #[test]
    fn has_every_part_needs_each_name() {
        let model = watch();
        let mut parts = match_roblox_parts(&model, &uploaded_model(&model)).unwrap();
        parts.remove(&model.parts()[0].name);
        assert!(!has_every_part(&model, &parts));
        assert!(apply_roblox_parts(&mut watch(), &parts).is_err());
    }
}
