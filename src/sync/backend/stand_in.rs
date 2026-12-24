//! Stands in for what Roblox makes of an uploaded FBX in tests, by what was
//! measured of its import: of plain files, and of one with skins, whose upload
//! this has to make as Roblox did (the tests below).

use crate::{asset::Asset, hash::Hash, model, upright};
use anyhow::Context;
use bytes::Bytes;
use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{CFrame, Content, Variant, Vector3},
};
use std::{collections::HashMap, env};

/// The size of a mesh file's vertex, of its weights, a face and a bone, of the
/// two levels of detail rbx-fbx writes, and where in a bone its place is.
const VERTEX: usize = 40;
const ENVELOPE: usize = 8;
const FACE: usize = 12;
const LODS: usize = 8;
const BONE: usize = 60;
const BONE_PLACE: usize = 12;

const PLAIN_VERSION: &[u8] = b"version 2.00\n";

pub struct StandIn {
    pub model: Bytes,
    /// The file of each mesh of an FBX with skins, by its id
    pub meshes: HashMap<u64, Bytes>,
}

impl StandIn {
    /// What Roblox makes of the FBX uploaded as `uploaded`, or else as `asset`
    /// would be. None outside tests. The `ASPHALT_TEST` "sideways" is a Roblox
    /// that the rewrite doesn't suit. Others are Robloxes that differ in what
    /// they make of an FBX with skins: "constant" gives each mesh the turn of
    /// Blender's default export, not its node's, which the measured upload
    /// can't tell apart, "bone_axes_kept" doesn't turn a bone's own axes,
    /// "plain_turned" gives those without skins half a turn, which leaves their
    /// sizes, and "unskinned" drops the skins.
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

    /// A MeshPart for each mesh, named after its node, in centimetres.
    fn of(asset: &Asset, uploaded: &[u8], test: &str) -> anyhow::Result<Self> {
        let tree = model::build(uploaded, &asset.beside, "model")?;
        let has_skins = upright::has_skins(uploaded);
        let mut roblox = WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = roblox.insert(roblox.root_ref(), InstanceBuilder::new("Model"));
        let mut meshes = HashMap::new();
        for file in tree.files() {
            if model::extension(file) != "mesh" {
                continue;
            }
            let id = Hash::new_from_bytes(&file.bytes).as_u64();
            let part = tree
                .dom()
                .get_by_ref(file.instance)
                .context("Failed to get a part")?;
            let property = |name: &str| part.properties.get(&name.into());
            let mut size = None;
            if has_skins {
                let frame = match property("CFrame") {
                    Some(Variant::CFrame(frame)) if test != "constant" => *frame,
                    _ => CFrame::identity(),
                };
                let (mesh, bounds) = in_skinned(&file.bytes, &frame, uploaded, &file.node, test)?;
                meshes.insert(id, mesh.into());
                size = Some(bounds);
            } else if let Some(Variant::Vector3(own)) = property("Size") {
                // The geometry given half a turn about its Y. rbx-fbx's has its
                // Y and Z swapped.
                size = Some([own.x * 100.0, own.z * 100.0, own.y * 100.0]);
            }
            let mut stand_in = InstanceBuilder::new("MeshPart")
                .with_name(file.node.as_str())
                .with_property(
                    "MeshContent",
                    Content::from_uri(format!("rbxassetid://{id}")),
                );
            if let Some([x, y, z]) = size {
                stand_in = stand_in.with_property("InitialSize", Vector3::new(x, y, z));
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

/// The mesh Roblox makes of `mesh`, which rbx-fbx made of the node `node` of
/// the FBX `uploaded`, with skins, and its size.
///
/// rbx-fbx's mesh is the file's, by its node's rotation and half a turn about
/// Y, in the space of its part, which `frame` is the place of, so taking it
/// from that space gives Roblox's. A bone's own axes are turned too, and each
/// bone above the skin's is there.
fn in_skinned(
    mesh: &[u8],
    frame: &CFrame,
    uploaded: &[u8],
    node: &str,
    test: &str,
) -> anyhow::Result<(Vec<u8>, [f32; 3])> {
    let is_plain = mesh.starts_with(PLAIN_VERSION);
    let mut mesh = mesh.to_vec();
    if !is_plain && test == "unskinned" {
        mesh = unskinned(&mesh);
    }
    let rows = frame.orientation;
    let is_half_turned = is_plain && test == "plain_turned";
    let turn = |v: [f32; 3]| {
        let [x, y, z] =
            [rows.x, rows.y, rows.z].map(|row| row.x * v[0] + row.y * v[1] + row.z * v[2]);
        if is_half_turned {
            [-x, y, -z]
        } else {
            [x, y, z]
        }
    };
    let place = |v: [f32; 3]| turn(v).map(|value| value * 100.0);

    let layout = Layout::of(&mesh);
    let mut low = [f32::INFINITY; 3];
    let mut high = [f32::NEG_INFINITY; 3];
    for vertex in 0..layout.vertices {
        let at = layout.header + vertex * VERTEX;
        let position = edit(&mut mesh, at, [0, 1, 2], place);
        edit(&mut mesh, at, [3, 4, 5], turn);
        for axis in 0..3 {
            low[axis] = low[axis].min(position[axis]);
            high[axis] = high[axis].max(position[axis]);
        }
    }
    let size = [high[0] - low[0], high[1] - low[1], high[2] - low[2]];

    for bone in 0..layout.bones {
        let at = layout.first_bone() + bone * BONE + BONE_PLACE;
        // A rotation is by rows, so each column is a stride apart.
        for column in 0..3 {
            edit(&mut mesh, at, [column, column + 3, column + 6], turn);
        }
        for row in (0..3).filter(|_| test != "bone_axes_kept") {
            let row = [row * 3, row * 3 + 1, row * 3 + 2];
            edit(&mut mesh, at, row, |[x, y, z]| [-x, y, -z]);
        }
        edit(&mut mesh, at, [9, 10, 11], place);
    }
    if layout.bones > 0 {
        mesh = with_ancestors(&mesh, &layout, &upright::skeleton(uploaded, node)?)?;
    }
    Ok((mesh, size))
}

/// Replaces three numbers from `at` on, and gives the new ones.
fn edit(
    mesh: &mut [u8],
    at: usize,
    indices: [usize; 3],
    edit: impl Fn([f32; 3]) -> [f32; 3],
) -> [f32; 3] {
    let places = indices.map(|index| at + index * 4);
    let values = places.map(|at| f32::from_le_bytes(mesh[at..at + 4].try_into().unwrap()));
    let values = edit(values);
    for (at, value) in places.into_iter().zip(values) {
        mesh[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    values
}

/// How many of each a mesh file as rbx-fbx writes one has, 2.00 or 4.00.
struct Layout {
    header: usize,
    vertices: usize,
    faces: usize,
    bones: usize,
    /// The bytes of the bones' names
    names: usize,
}

impl Layout {
    fn of(mesh: &[u8]) -> Self {
        let count = |at: usize| u32::from_le_bytes(mesh[at..at + 4].try_into().unwrap()) as usize;
        let is_plain = mesh.starts_with(PLAIN_VERSION);
        let bones = usize::from(u16::from_le_bytes([mesh[27], mesh[28]]));
        Self {
            header: PLAIN_VERSION.len() + if is_plain { 12 } else { 24 },
            vertices: count(17),
            faces: count(21),
            bones: if is_plain { 0 } else { bones },
            names: if is_plain { 0 } else { count(29) },
        }
    }

    /// Where the bones are in a skinned one.
    fn first_bone(&self) -> usize {
        self.header + self.vertices * (VERTEX + ENVELOPE) + self.faces * FACE + LODS
    }
}

/// A skinned mesh with the bones of `skeleton` it hasn't, which move nothing,
/// and each bone's parent there.
fn with_ancestors(
    mesh: &[u8],
    layout: &Layout,
    skeleton: &[upright::Bone],
) -> anyhow::Result<Vec<u8>> {
    let (start, rest) = mesh.split_at(layout.first_bone());
    let (records, rest) = rest.split_at(layout.bones * BONE);
    let (names, subsets) = rest.split_at(layout.names);
    let (records, _) = records.as_chunks::<BONE>();
    let mut records = records.to_vec();
    let mut names = names.to_vec();
    let mut index_of: HashMap<String, usize> = HashMap::new();
    for (index, record) in records.iter().enumerate() {
        let at = u32::from_le_bytes(record[..4].try_into()?) as usize;
        let name = names[at..].split(|byte| *byte == 0).next();
        let name = String::from_utf8(name.unwrap_or_default().to_vec())?;
        index_of.insert(name, index);
    }

    // A bone the mesh has tells where the file's world is from it.
    let known = skeleton.iter().find_map(|bone| {
        let record = &records[*index_of.get(&bone.name)?];
        let place =
            [48, 52, 56].map(|at| f32::from_le_bytes(record[at..at + 4].try_into().unwrap()));
        Some((place, bone.place.translation))
    });
    let (known, from) = known.context("A skin has none of its bones")?;
    for bone in skeleton {
        if index_of.contains_key(&bone.name) {
            continue;
        }
        let mut record = [0; BONE];
        record[..4].copy_from_slice(&(names.len() as u32).to_le_bytes());
        names.extend(bone.name.bytes().chain([0]));
        let columns = [0, 1, 2].map(|column| bone.place.linear.map(|row| row[column]));
        let lengths = columns.map(|column| column.map(|value| value * value).iter().sum::<f64>());
        let mut values = Vec::new();
        for (row, sign) in [(0, -1.0), (1, 1.0), (2, -1.0)] {
            for (column, own_sign) in [(0, -1.0), (1, 1.0), (2, -1.0)] {
                let value = columns[column][row] / lengths[column].sqrt();
                values.push((value * sign * own_sign) as f32);
            }
        }
        let at = bone.place.translation;
        let offset = [from[0] - at[0], at[1] - from[1], from[2] - at[2]];
        values.extend([0, 1, 2].map(|axis| known[axis] + offset[axis] as f32));
        for (index, value) in values.into_iter().enumerate() {
            let at = BONE_PLACE + index * 4;
            record[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        index_of.insert(bone.name.clone(), records.len());
        records.push(record);
    }
    for bone in skeleton {
        let parent = bone.parent.map(|parent| index_of[&skeleton[parent].name]);
        let parent = parent
            .map_or(u16::MAX, |parent| parent as u16)
            .to_le_bytes();
        let record = &mut records[index_of[&bone.name]];
        record[4..6].copy_from_slice(&parent);
        record[6..8].copy_from_slice(&parent);
    }

    let mut out = start.to_vec();
    out[27..29].copy_from_slice(&(records.len() as u16).to_le_bytes());
    out[29..33].copy_from_slice(&(names.len() as u32).to_le_bytes());
    out.extend_from_slice(records.as_flattened());
    out.extend_from_slice(&names);
    out.extend_from_slice(subsets);
    Ok(out)
}

/// The vertices and faces alone of a skinned mesh file, as a 2.00 file.
fn unskinned(mesh: &[u8]) -> Vec<u8> {
    let layout = Layout::of(mesh);
    let vertices_end = layout.header + layout.vertices * VERTEX;
    let first_face = vertices_end + layout.vertices * ENVELOPE;
    let mut out = [PLAIN_VERSION, b"\x0c\x00\x28\x0c"].concat();
    out.extend_from_slice(&mesh[17..25]);
    out.extend_from_slice(&mesh[layout.header..vertices_end]);
    out.extend_from_slice(&mesh[first_face..first_face + layout.faces * FACE]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skinned_fixture as fixture;
    use std::collections::BTreeMap;

    /// What an Asphalt that rewrote the fixture as a plain file uploaded of it,
    /// as the one whose upload was measured did.
    const AS_PLAIN: &[u8] = include_bytes!("../../../tests/assets/fbx/skinned_as_plain_upload.fbx");

    #[derive(Clone, Debug)]
    struct Bone {
        parent: Option<String>,
        /// By rows
        rotation: [[f32; 3]; 3],
        position: [f32; 3],
    }

    struct Mesh {
        /// Each vertex's position and normal
        vertices: Vec<[[f32; 3]; 2]>,
        bones: BTreeMap<String, Bone>,
    }

    fn read(mesh: &[u8]) -> Mesh {
        let layout = Layout::of(mesh);
        let vector = |at: usize| {
            [0, 4, 8].map(|offset| {
                f32::from_le_bytes(mesh[at + offset..at + offset + 4].try_into().unwrap())
            })
        };
        let vertices = (0..layout.vertices).map(|index| layout.header + index * VERTEX);
        let record = |index: usize| layout.first_bone() + index * BONE;
        let name = |index: usize| {
            let at = u32::from_le_bytes(mesh[record(index)..][..4].try_into().unwrap()) as usize;
            let mut names = mesh[record(layout.bones) + at..].split(|byte| *byte == 0);
            String::from_utf8(names.next().unwrap().to_vec()).unwrap()
        };
        let bones = (0..layout.bones).map(|index| {
            let at = record(index);
            let parent = u16::from_le_bytes([mesh[at + 4], mesh[at + 5]]);
            let bone = Bone {
                parent: (parent != u16::MAX).then(|| name(parent.into())),
                rotation: [12, 24, 36].map(|offset| vector(at + offset)),
                position: vector(at + 48),
            };
            (name(index), bone)
        });
        Mesh {
            vertices: vertices.map(|at| [vector(at), vector(at + 12)]).collect(),
            bones: bones.collect(),
        }
    }

    /// Each new mesh of an FBX, and what's uploaded for it.
    fn own(fbx: &[u8]) -> (BTreeMap<String, Mesh>, Vec<u8>) {
        let tree = model::build(fbx, &BTreeMap::new(), "model").unwrap();
        let meshes = model::new_meshes(&tree, &model::new_files(&tree), fbx).unwrap();
        let read = |mesh: &model::NewMesh| read(&tree.files()[mesh.file].bytes);
        let own = meshes.iter().map(|mesh| (mesh.name.clone(), read(mesh)));
        let own = own.collect();
        (own, model::upload_data(fbx, &tree, &meshes).unwrap())
    }

    /// Each mesh the stand-in makes of an uploaded FBX, by its part's name, and
    /// its InitialSize.
    fn made(uploaded: &[u8], test: &str) -> BTreeMap<String, (Mesh, [f32; 3])> {
        let asset = Asset::new("beast.fbx".into(), uploaded.to_vec().into()).unwrap();
        let stand_in = StandIn::of(&asset, uploaded, test).unwrap();
        let model: WeakDom = rbx_binary::from_reader(&stand_in.model[..]).unwrap();
        let parts = model.descendants().filter(|part| part.class == "MeshPart");
        parts
            .map(|part| {
                let property = |name: &str| part.properties.get(&name.into());
                let Some(Variant::Content(uri)) = property("MeshContent") else {
                    panic!("{} has no MeshContent", part.name);
                };
                let id = model::asset_id(uri.as_uri().unwrap()).unwrap();
                let Some(Variant::Vector3(size)) = property("InitialSize") else {
                    panic!("{} has no InitialSize", part.name);
                };
                let mesh = read(&stand_in.meshes[&id]);
                (part.name.clone(), (mesh, [size.x, size.y, size.z]))
            })
            .collect()
    }

    fn is_near(a: [f32; 3], b: [f32; 3], tolerance: f32) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() <= tolerance)
    }

    fn assert_near(a: [f32; 3], b: [f32; 3], tolerance: f32, what: &str) {
        assert!(is_near(a, b, tolerance), "{what}: {a:?} isn't {b:?}");
    }

    /// Checks that `made` are `own` by `turn`, in centimetres, and the bones'
    /// own axes by `turn_axes`, which takes a row of a rotation.
    fn assert_made(
        own: &BTreeMap<String, Mesh>,
        made: &BTreeMap<String, (Mesh, [f32; 3])>,
        turn: fn([f32; 3]) -> [f32; 3],
        turn_axes: fn([f32; 3]) -> [f32; 3],
    ) {
        assert!(own.keys().eq(made.keys()));
        for (name, own) in own {
            let made = &made[name].0;
            let far = own.vertices.iter().flat_map(|[position, _]| position);
            let far = far.fold(0.0, |a: f32, b| a.max(b.abs())) * 100.0;
            // rbx-fbx merges vertices that are equal, which rounding decides.
            for [position, normal] in &own.vertices {
                let position = turn(*position).map(|value| value * 100.0);
                let normal = turn(*normal);
                let is_there = made.vertices.iter().any(|made| {
                    is_near(made[0], position, far * 1e-4) && is_near(made[1], normal, 5e-3)
                });
                assert!(
                    is_there,
                    "{name} has no vertex at {position:?} facing {normal:?}"
                );
            }
            for (bone, own) in &own.bones {
                let made = &made.bones[bone];
                let position = turn(own.position).map(|value| value * 100.0);
                let far = position.iter().fold(far, |a, b| a.max(b.abs()));
                assert_near(made.position, position, far * 1e-4, bone);
                let columns = [0, 1, 2].map(|at| turn(own.rotation.map(|row| row[at])));
                let rows = [0, 1, 2].map(|at| turn_axes(columns.map(|column| column[at])));
                for (made, row) in made.rotation.into_iter().zip(rows) {
                    assert_near(made, row, 1e-3, bone);
                }
            }
        }
    }

    /// The turn Roblox's meshes had from rbx-fbx's, in the upload that was
    /// measured.
    fn measured_turn([x, y, z]: [f32; 3]) -> [f32; 3] {
        [x, -z, y]
    }

    fn half_turn([x, y, z]: [f32; 3]) -> [f32; 3] {
        [-x, y, -z]
    }

    /// The proof that this stands in for Roblox: it makes of such an upload
    /// what Roblox did.
    #[test]
    fn an_upload_made_as_a_plain_file_comes_out_as_measured() {
        let (own, _) = own(&fixture::fbx());
        let made = made(AS_PLAIN, "true");
        assert_made(&own, &made, measured_turn, half_turn);

        // Each bone measured was bound as the half turn by rbx-fbx, and by
        // Roblox with these columns.
        let columns = [[-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, -1.0]].map(measured_turn);
        let rows = [0, 1, 2].map(|at| half_turn(columns.map(|column| column[at])));
        let columns = [0, 1, 2].map(|at| rows.map(|row| row[at]));
        assert_eq!(
            columns,
            [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, -1.0, 0.0]]
        );

        // The bones over the wing's own are there, without a weight.
        let bones = &made["LeftWing"].0.bones;
        assert!(!own["LeftWing"].bones.contains_key("LeftWing"));
        assert_eq!(bones["LeftTip"].parent.as_deref(), Some("LeftWing"));
        assert_eq!(bones["LeftWing"].parent.as_deref(), Some("Body"));
        assert_eq!(bones["Body"].parent, None);
    }

    #[test]
    fn the_upload_comes_out_as_rbx_fbx_makes_it() {
        let (own, uploaded) = own(&fixture::fbx());
        for test in ["true", "constant"] {
            assert_made(&own, &made(&uploaded, test), |v| v, |v| v);
        }
    }

    /// Checks the FBX with skins `ASPHALT_SKINNED_FILE`, and what was uploaded
    /// of it as a plain file, `ASPHALT_SKINNED_AS_PLAIN`, whose InitialSizes it
    /// prints.
    #[test]
    #[ignore = "needs files from outside the repository"]
    fn a_real_upload_comes_out_as_measured() {
        let file = |name: &str| std::fs::read(env::var_os(name).unwrap()).unwrap();
        let (own, uploaded) = own(&file("ASPHALT_SKINNED_FILE"));
        for test in ["true", "constant"] {
            assert_made(&own, &made(&uploaded, test), |v| v, |v| v);
        }
        let measured = made(&file("ASPHALT_SKINNED_AS_PLAIN"), "true");
        assert_made(&own, &measured, measured_turn, half_turn);
        for (name, (mesh, [x, y, z])) in measured {
            let own = &own[&name].bones;
            for bone in own.keys() {
                for (row, expected) in mesh.bones[bone].rotation.into_iter().zip([
                    [1.0, 0.0, 0.0],
                    [0.0, 0.0, -1.0],
                    [0.0, 1.0, 0.0],
                ]) {
                    assert_near(row, expected, 1e-3, bone);
                }
            }
            let ancestors = mesh.bones.keys().filter(|bone| !own.contains_key(*bone));
            let ancestors: Vec<_> = ancestors.collect();
            println!("{name} {x} {y} {z} bones {} {ancestors:?}", own.len());
        }
    }
}
