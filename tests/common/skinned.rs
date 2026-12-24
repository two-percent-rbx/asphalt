//! An FBX of a skinned model, shared by the unit tests and the test crates.

use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{CFrame, Content, Matrix3, Variant, Vector3},
};

/// The names of its skinned parts, and of the plain one.
#[allow(dead_code)]
pub const SKINNED: [&str; 2] = ["LeftWing", "RightWing"];
#[allow(dead_code)]
pub const PLAIN: &str = "Body";

/// A solid whose bounds are [`SIZE`], centred, and that no turn or mirror takes
/// to itself.
const VERTICES: [[f32; 3]; 5] = [
    [-1.0, -0.5, -0.25],
    [1.0, 0.0, 0.0],
    [-0.5, 0.5, 0.0],
    [0.25, -0.25, 0.25],
    [0.5, 0.25, 0.125],
];
const SIZE: [f32; 3] = [2.0, 1.0, 0.5];
const FACES: [[u32; 3]; 5] = [[0, 2, 1], [0, 1, 3], [0, 3, 2], [3, 4, 2], [3, 1, 4]];
/// How much, out of 255, the first of a wing's two bones moves each vertex, the
/// second moving it the rest.
const WEIGHTS: [u8; 5] = [255, 0, 200, 90, 30];

/// The FBX rbx-fbx writes of a model of a plain part, turned, and two skinned
/// ones joined to it that share a bone, each mesh changed since, as one edited
/// in Blender is.
pub fn fbx() -> Vec<u8> {
    write(false)
}

/// [`fbx`] with its left wing turned.
#[allow(dead_code)]
pub fn fbx_turned() -> Vec<u8> {
    write(true)
}

fn write(is_turned: bool) -> Vec<u8> {
    let at = |[x, y, z]: [f32; 3], orientation| CFrame::new(Vector3::new(x, y, z), orientation);
    let turned = Matrix3::new(
        Vector3::new(0.8, 0.0, 0.6),
        Vector3::new(0.36, 0.8, -0.48),
        Vector3::new(-0.48, 0.6, 0.64),
    );
    let body = at([0.0, 3.0, 0.0], turned);
    let left = if is_turned {
        turned
    } else {
        Matrix3::identity()
    };
    let wings = [
        at([-4.0, 5.0, 1.0], left),
        at([3.5, 5.5, 1.5], Matrix3::identity()),
    ];
    // Each wing's bone of its own, then the one they share.
    let bones = [
        ("LeftTip", at([-4.75, 5.25, 1.0], turned)),
        ("RightTip", at([4.0, 5.5, 1.25], turned.transpose())),
        ("Spine", at([0.25, 4.5, 0.5], turned)),
    ];

    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let model = dom.insert(
        dom.root_ref(),
        InstanceBuilder::new("Model").with_name("beast"),
    );
    let mut assets = rbx_fbx::Assets::new();
    let mut add_part = |dom: &mut WeakDom, name: &str, place: CFrame, mesh: Vec<u8>, id: u32| {
        let uri = format!("rbxassetid://{id}");
        assets.0.insert(rbx_fbx::AssetKey::Uri(uri.clone()), mesh);
        let [x, y, z] = SIZE;
        dom.insert(
            model,
            InstanceBuilder::new("MeshPart")
                .with_name(name)
                .with_property("CFrame", place)
                .with_property("Size", Vector3::new(x, y, z))
                .with_property("InitialSize", Vector3::new(x, y, z))
                .with_property("HasSkinnedMesh", name != PLAIN)
                .with_property("MeshContent", Content::from_uri(uri)),
        )
    };
    let body_part = add_part(&mut dom, PLAIN, body, mesh(&[]), 1);
    for (index, name) in SKINNED.into_iter().enumerate() {
        let of_wing =
            |(name, place): (&'static str, CFrame)| (name, relative(&wings[index], &place));
        let skin = [of_wing(bones[index]), of_wing(bones[2])];
        let wing = add_part(&mut dom, name, wings[index], mesh(&skin), 2 + index as u32);
        dom.insert(
            wing,
            InstanceBuilder::new("Motor6D")
                .with_name(name)
                .with_property("C0", relative(&body, &wings[index]))
                .with_property("Part0", Variant::Ref(body_part))
                .with_property("Part1", Variant::Ref(wing)),
        );
        dom.insert(
            wing,
            InstanceBuilder::new("Bone")
                .with_name(skin[0].0)
                .with_property("CFrame", skin[0].1),
        );
    }
    dom.insert(
        body_part,
        InstanceBuilder::new("Bone")
            .with_name(bones[2].0)
            .with_property("CFrame", relative(&body, &bones[2].1)),
    );

    let mut fbx = rbx_fbx::tree_to_fbx(&dom, &[model], &assets).unwrap();
    change_mesh_hashes(&mut fbx);
    fbx
}

/// Where `place` is from `from`.
fn relative(from: &CFrame, place: &CFrame) -> CFrame {
    let turn = |v: Vector3| {
        let Matrix3 { x, y, z } = from.orientation.transpose();
        let dot = |row: Vector3| row.x * v.x + row.y * v.y + row.z * v.z;
        Vector3::new(dot(x), dot(y), dot(z))
    };
    let (a, b) = (from.position, place.position);
    let columns = place.orientation.transpose();
    let columns = Matrix3::new(turn(columns.x), turn(columns.y), turn(columns.z));
    let offset = Vector3::new(b.x - a.x, b.y - a.y, b.z - a.z);
    CFrame::new(turn(offset), columns.transpose())
}

/// Changes the hash each mesh is known unchanged by.
fn change_mesh_hashes(fbx: &mut [u8]) {
    let key = b"roblox_mesh_hash";
    let mut at = 0;
    while let Some(found) = fbx[at..].windows(key.len()).position(|bytes| bytes == key) {
        let start = at + found + key.len();
        let hash = fbx[start..]
            .windows(64)
            .position(|bytes| bytes.iter().all(u8::is_ascii_hexdigit))
            .expect("a hash follows its name");
        let digit = &mut fbx[start + hash];
        *digit = if *digit == b'0' { b'1' } else { b'0' };
        at = start + hash + 64;
    }
}

/// A mesh file, of version 4.00 with the two bones of a skin, or 2.00 without.
fn mesh(bones: &[(&str, CFrame)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let names: Vec<u8> = bones
        .iter()
        .flat_map(|(name, _)| name.bytes().chain([0]))
        .collect();
    let [vertices, faces] = [VERTICES.len() as u32, FACES.len() as u32];
    if bones.is_empty() {
        bytes.extend(b"version 2.00\n\x0c\x00\x28\x0c");
        bytes.extend(vertices.to_le_bytes());
        bytes.extend(faces.to_le_bytes());
    } else {
        bytes.extend(b"version 4.00\n\x18\x00\x00\x00");
        bytes.extend(vertices.to_le_bytes());
        bytes.extend(faces.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend((bones.len() as u16).to_le_bytes());
        bytes.extend((names.len() as u32).to_le_bytes());
        bytes.extend([1, 0, 0, 0]);
    }
    for [x, y, z] in VERTICES {
        for value in [x, y, z, 0.0, 0.6, 0.8, x, y] {
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend([127, 0, 0, 127, 255, 255, 255, 255]);
    }
    if !bones.is_empty() {
        for weight in WEIGHTS {
            bytes.extend([0, 1, 0, 0, weight, 255 - weight, 0, 0]);
        }
    }
    for index in FACES.as_flattened() {
        bytes.extend(index.to_le_bytes());
    }
    if bones.is_empty() {
        return bytes;
    }
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(faces.to_le_bytes());
    let mut name_at = 0u32;
    for (name, place) in bones {
        bytes.extend(name_at.to_le_bytes());
        bytes.extend([255; 4]);
        bytes.extend(1.0f32.to_le_bytes());
        let Matrix3 { x, y, z } = place.orientation;
        for row in [x, y, z, place.position] {
            for value in [row.x, row.y, row.z] {
                bytes.extend(value.to_le_bytes());
            }
        }
        name_at += name.len() as u32 + 1;
    }
    bytes.extend(names);
    for value in [0, faces, 0, vertices, bones.len() as u32] {
        bytes.extend(value.to_le_bytes());
    }
    for slot in 0..26u16 {
        let bone = if slot < 2 { slot } else { u16::MAX };
        bytes.extend(bone.to_le_bytes());
    }
    bytes
}
