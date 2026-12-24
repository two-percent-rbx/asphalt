//! Stands in for what Roblox makes of an uploaded FBX in tests, by what was
//! measured of its import.

use crate::{asset::Asset, hash::Hash, model};
use anyhow::Context;
use bytes::Bytes;
use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{Content, Variant, Vector3},
};
use std::{collections::HashMap, env};

/// How many bytes a skinned mesh file has before its vertices, a vertex has,
/// its weights have, a face has, a bone has before its place, and in all.
const HEADER: usize = 13 + 24;
const VERTEX: usize = 40;
const ENVELOPE: usize = 8;
const FACE: usize = 12;
const LODS: usize = 8;
const BONE_PLACE: usize = 12;
const BONE: usize = 60;

pub struct StandIn {
    pub model: Bytes,
    /// The file of each skinned mesh of the model, by its id
    pub meshes: HashMap<u64, Bytes>,
}

impl StandIn {
    /// What Roblox makes of the FBX uploaded as `uploaded`, or else as `asset`
    /// would be. None outside tests. The `ASPHALT_TEST` "sideways" is a Roblox
    /// that the rewrite doesn't suit, "bones_turned" one that turns a skin's
    /// bones and "unskinned" one that drops them.
    pub fn new(
        asset: &Asset,
        tree: &rbx_fbx::Tree,
        meshes: &[model::NewMesh],
        uploaded: Option<&Bytes>,
    ) -> anyhow::Result<Option<Self>> {
        let Ok(test) = env::var("ASPHALT_TEST") else {
            return Ok(None);
        };
        let uploaded = match uploaded {
            _ if test == "sideways" => asset.data.clone(),
            Some(uploaded) => uploaded.clone(),
            None => model::upload_data(&asset.data, tree, meshes)?.into(),
        };
        Self::of(asset, &uploaded, &test).map(Some)
    }

    /// A MeshPart for each mesh, named after its node, whose mesh is the file's
    /// geometry turned half a turn about its Y, in centimetres. rbx-fbx's has
    /// the geometry's Y and Z swapped.
    fn of(asset: &Asset, uploaded: &[u8], test: &str) -> anyhow::Result<Self> {
        let tree = model::build(uploaded, &asset.beside, "model")?;
        let mut roblox = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = roblox.insert(roblox.root_ref(), InstanceBuilder::new("Model"));
        let mut meshes = HashMap::new();
        for file in tree.files() {
            if model::extension(file) != "mesh" {
                continue;
            }
            let id = Hash::new_from_bytes(&file.bytes).as_u64();
            let is_skinned = !file.bytes.starts_with(b"version 2.00\n");
            if is_skinned && test == "unskinned" {
                meshes.insert(id, unskinned(&file.bytes).into());
            } else if is_skinned {
                meshes.insert(id, turned(&file.bytes, test == "bones_turned").into());
            }
            let part = tree
                .dom()
                .get_by_ref(file.instance)
                .context("Failed to get a part")?;
            let mut stand_in = InstanceBuilder::new("MeshPart")
                .with_name(file.node.as_str())
                .with_property(
                    "MeshContent",
                    Content::from_uri(format!("rbxassetid://{id}")),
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
        Ok(Self {
            model: data.into(),
            meshes,
        })
    }
}

/// The vertices and faces alone of a skinned mesh file as rbx-fbx writes one,
/// as a 2.00 file.
fn unskinned(mesh: &[u8]) -> Vec<u8> {
    let count = |at: usize| u32::from_le_bytes(mesh[at..at + 4].try_into().unwrap()) as usize;
    let (vertices, faces) = (count(17), count(21));
    let vertices_end = HEADER + vertices * VERTEX;
    let first_face = vertices_end + vertices * ENVELOPE;
    let mut out = b"version 2.00\n\x0c\x00\x28\x0c".to_vec();
    out.extend_from_slice(&mesh[17..25]);
    out.extend_from_slice(&mesh[HEADER..vertices_end]);
    out.extend_from_slice(&mesh[first_face..first_face + faces * FACE]);
    out
}

/// A skinned mesh file as rbx-fbx writes one, 4.00, turned from rbx-fbx's axes
/// of an uploaded geometry to Roblox's and taken to centimetres.
fn turned(mesh: &[u8], turns_bones: bool) -> Vec<u8> {
    let mut mesh = mesh.to_vec();
    let count = |at: usize| u32::from_le_bytes(mesh[at..at + 4].try_into().unwrap()) as usize;
    let (vertices, faces) = (count(17), count(21));
    let bones = usize::from(u16::from_le_bytes(mesh[27..29].try_into().unwrap()));
    let mut edit = |at: usize, indices: [usize; 3], edit: &dyn Fn([f32; 3]) -> [f32; 3]| {
        let places = indices.map(|index| at + index * 4);
        let values = places.map(|at| f32::from_le_bytes(mesh[at..at + 4].try_into().unwrap()));
        for (at, value) in places.into_iter().zip(edit(values)) {
            mesh[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
    };
    let turn = |[x, y, z]: [f32; 3]| [x, z, -y];
    let place = |vector: [f32; 3]| turn(vector).map(|value| value * 100.0);

    for vertex in 0..vertices {
        let at = HEADER + vertex * VERTEX;
        edit(at, [0, 1, 2], &place);
        edit(at, [3, 4, 5], &turn);
    }
    let first_bone = HEADER + vertices * (VERTEX + ENVELOPE) + faces * FACE + LODS;
    for bone in 0..bones {
        let at = first_bone + bone * BONE + BONE_PLACE;
        // A rotation is by rows, so each column is a stride apart.
        for column in 0..3 {
            edit(at, [column, column + 3, column + 6], &turn);
        }
        if turns_bones {
            for row in 0..3 {
                edit(at, [row * 3, row * 3 + 1, row * 3 + 2], &|[x, y, z]| {
                    [-x, y, -z]
                });
            }
        }
        edit(at, [9, 10, 11], &place);
    }
    mesh
}
