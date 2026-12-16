//! Rigged models that rbx-fbx builds from FBX files, and the meshes Roblox
//! made of the same FBX when it was uploaded.

use anyhow::{Context, bail};
use rbx_dom_weak::{
    WeakDom,
    types::{CFrame, Matrix3, Ref, Variant},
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

/// The parts of Roblox's model that match the model's, and the names of those
/// turned where the model's aren't, or the reverse.
#[derive(Debug)]
pub struct Matched {
    pub parts: RobloxParts,
    pub turned: Vec<String>,
}

/// Finds Roblox's MeshPart for each of the model's parts, by name, in what
/// Roblox made of the uploaded FBX.
pub fn match_roblox_parts(model: &Model, roblox: &WeakDom) -> anyhow::Result<Matched> {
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
    let mut turned = Vec::new();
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

        let own = model
            .dom()
            .get_by_ref(part.referent)
            .context("Failed to get the model's part")?;
        if is_turned(&own.properties) != is_turned(&roblox_part.properties) {
            turned.push(part.name.clone());
        }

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

    Ok(Matched { parts, turned })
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

fn is_turned(properties: &Properties) -> bool {
    match properties.get(&"CFrame".into()) {
        Some(Variant::CFrame(cframe)) => is_turned_cframe(cframe),
        _ => false,
    }
}

fn is_turned_cframe(cframe: &CFrame) -> bool {
    let rows = [
        cframe.orientation.x,
        cframe.orientation.y,
        cframe.orientation.z,
    ];
    let identity = Matrix3::identity();
    let identity = [identity.x, identity.y, identity.z];
    rows.iter().zip(identity).any(|(row, expected)| {
        (row.x - expected.x).abs() > 1e-3
            || (row.y - expected.y).abs() > 1e-3
            || (row.z - expected.z).abs() > 1e-3
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_dom_weak::{
        InstanceBuilder,
        types::{Content, Vector3},
    };

    fn watch() -> Model {
        build(
            include_bytes!("../tests/assets/fbx/rigged_watch.fbx"),
            "watch",
        )
        .unwrap()
    }

    fn part_cframe(model: &Model, name: &str) -> CFrame {
        let part = model.parts().iter().find(|part| part.name == name).unwrap();
        let instance = model.dom().get_by_ref(part.referent).unwrap();
        match instance.properties.get(&"CFrame".into()) {
            Some(Variant::CFrame(cframe)) => *cframe,
            _ => panic!("{name} has no CFrame"),
        }
    }

    /// A model as Roblox's import makes one: its parts named after the FBX's
    /// meshes, each with an uploaded mesh and its size in centimetres.
    fn roblox_model(model: &Model, turned: Option<&str>) -> WeakDom {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.insert(
            dom.root_ref(),
            InstanceBuilder::new("Model").with_name("watch"),
        );
        for (index, part) in model.parts().iter().enumerate() {
            let mut cframe = part_cframe(model, &part.name);
            if turned == Some(part.name.as_str()) {
                cframe.orientation = if is_turned_cframe(&cframe) {
                    Matrix3::identity()
                } else {
                    Matrix3::new(
                        Vector3::new(0.0, -1.0, 0.0),
                        Vector3::new(1.0, 0.0, 0.0),
                        Vector3::new(0.0, 0.0, 1.0),
                    )
                };
            }
            dom.insert(
                root,
                InstanceBuilder::new("MeshPart")
                    .with_name(part.name.as_str())
                    .with_property(
                        "MeshContent",
                        Content::from_uri(format!("rbxassetid://{}", 1000 + index)),
                    )
                    .with_property(
                        "InitialSize",
                        Vector3::new(
                            part.size[0] * 100.0,
                            part.size[1] * 100.0,
                            part.size[2] * 100.0,
                        ),
                    )
                    .with_property("CFrame", cframe),
            );
        }
        dom
    }

    #[test]
    fn matches_roblox_parts_by_name() {
        let mut model = watch();
        assert!(!model.parts().is_empty());
        let matched = match_roblox_parts(&model, &roblox_model(&model, None)).unwrap();
        assert!(matched.turned.is_empty(), "{:?}", matched.turned);
        assert!(has_every_part(&model, &matched.parts));

        apply_roblox_parts(&mut model, &matched.parts).unwrap();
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
            assert_eq!(
                [size.x, size.y, size.z],
                [
                    part.size[0] * 100.0,
                    part.size[1] * 100.0,
                    part.size[2] * 100.0
                ]
            );
        }
    }

    #[test]
    fn reads_a_mesh_id_property() {
        let model = watch();
        let mut roblox = roblox_model(&model, None);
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
        let matched = match_roblox_parts(&model, &roblox).unwrap();
        assert!(
            matched
                .parts
                .values()
                .all(|part| part.mesh_id == "rbxassetid://7")
        );
    }

    #[test]
    fn warns_of_a_part_turned_by_the_import() {
        let model = watch();
        let name = model.parts()[0].name.clone();
        let matched = match_roblox_parts(&model, &roblox_model(&model, Some(&name))).unwrap();
        assert_eq!(matched.turned, vec![name]);
    }

    #[test]
    fn refuses_a_roblox_model_without_a_part() {
        let model = watch();
        let mut roblox = roblox_model(&model, None);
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
        let mut parts = match_roblox_parts(&model, &roblox_model(&model, None))
            .unwrap()
            .parts;
        parts.remove(&model.parts()[0].name);
        assert!(!has_every_part(&model, &parts));
        assert!(apply_roblox_parts(&mut watch(), &parts).is_err());
    }
}
