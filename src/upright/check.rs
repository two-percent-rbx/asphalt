//! Checks that a skinned mesh is the one rbx-fbx made: its vertices, how much
//! each bone moves each, and where each bone is bound. Roblox draws a skinned
//! mesh by how far the model's `Bone`s are from where its bones are bound, so
//! one bound elsewhere shows bent.
//!
//! What Roblox should make of an FBX is checked before it's uploaded, and what
//! it made after.

use super::{
    skinned::{invert, place_in, read_clusters},
    *,
};
use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{Content, Vector3},
};
use rbx_fbx::{AssetKey, Assets};

/// How far a vertex or a bone may be from its own, against the longest side of
/// the part, or for a bone how far out it is. Roblox packs its meshes.
const PLACE_TOLERANCE: f64 = 0.005;
/// How far apart the entries of a bone's rotations may be.
const TURN_TOLERANCE: f64 = 0.01;
/// How far apart a bone's weights may be. Files have them out of 255.
const WEIGHT_TOLERANCE: f64 = 0.02;

/// How many bones Roblox moves a vertex by.
const MOST_BONES: usize = 4;

/// Each bone's weight on a vertex, by the bone's name.
type Weights = BTreeMap<String, f64>;

/// A skinned mesh in the space of a part it fills.
struct Skin {
    vertices: Vec<Vec3>,
    weights: Vec<Weights>,
    /// Where each bone that moves a vertex is bound
    bones: BTreeMap<String, Affine>,
}

/// Fails if Roblox shouldn't make the skinned mesh `own`, of the mesh `name` in
/// an FBX as it's uploaded. That's by what was measured of a plain mesh: its
/// geometry turned half a turn about its Y, here with where its bones are on
/// it. That the bones are turned so, and keep their own axes, is assumed.
pub fn check_uploaded_skin(
    uploaded: &[u8],
    name: &str,
    own: &[u8],
    size: [f32; 3],
) -> anyhow::Result<()> {
    let own = read_mesh(own, size).context("Failed to read rbx-fbx's mesh")?;
    let mut expected = read_uploaded(uploaded, name, size)?;
    // rbx-fbx keeps the largest weights of a vertex, and which of two that are
    // equal is no matter.
    let kept: HashSet<&String> = own.bones.keys().collect();
    expected.bones.retain(|bone, _| kept.contains(bone));
    compare(&own, &expected, |own, expected| {
        let sum: f64 = own.keys().filter_map(|bone| expected.get(bone)).sum();
        let kept = expected.iter().filter(|(bone, _)| own.contains_key(*bone));
        let kept: Weights = kept
            .map(|(bone, weight)| (bone.clone(), weight / sum))
            .collect();
        (expected.len() <= MOST_BONES && own.len() == expected.len() || own.len() == MOST_BONES)
            && is_same(own, &kept)
    })
}

/// Fails if `roblox`, the file of the mesh Roblox made of the skinned mesh
/// `own`, isn't the same mesh, but for a scale. Both are of a part of the Size
/// `size`.
pub fn check_skin(own: &[u8], roblox: &[u8], size: [f32; 3]) -> anyhow::Result<()> {
    let own = read_mesh(own, size).context("Failed to read rbx-fbx's mesh")?;
    let roblox = read_mesh(roblox, size).context("Failed to read Roblox's mesh")?;
    compare(&own, &roblox, is_same)
}

fn is_same(own: &Weights, other: &Weights) -> bool {
    own.keys().chain(other.keys()).all(|bone| {
        let [own, other] = [own, other].map(|weights| weights.get(bone).unwrap_or(&0.0));
        (own - other).abs() <= WEIGHT_TOLERANCE
    })
}

/// Fails if a bone or a vertex of `own` isn't in `other`, a vertex with weights
/// that `is_same` holds for.
fn compare(
    own: &Skin,
    other: &Skin,
    is_same: impl Fn(&Weights, &Weights) -> bool,
) -> anyhow::Result<()> {
    let mut low = [f64::INFINITY; 3];
    let mut high = [f64::NEG_INFINITY; 3];
    for vertex in &own.vertices {
        low = [0, 1, 2].map(|axis| vertex[axis].min(low[axis]));
        high = [0, 1, 2].map(|axis| vertex[axis].max(high[axis]));
    }
    let sides = [0, 1, 2].map(|axis| high[axis] - low[axis]);
    let longest = sides.into_iter().fold(0.0, f64::max);

    ensure!(!other.bones.is_empty(), "it isn't skinned to any bone");
    for (name, own) in &own.bones {
        let Some(other) = other.bones.get(name) else {
            bail!("its bone {name} is missing, or moves nothing");
        };
        let far = own.translation.iter().fold(longest, |a, b| b.abs().max(a));
        let off = distance(&own.translation, &other.translation);
        ensure!(
            off <= far * PLACE_TOLERANCE,
            "its bone {name} is bound {off:.3} studs from where rbx-fbx binds it"
        );
        let turns = own.linear.as_flattened().iter();
        let mut turns = turns.zip(other.linear.as_flattened());
        ensure!(
            turns.all(|(a, b)| (a - b).abs() <= TURN_TOLERANCE),
            "its bone {name} is bound turned from how rbx-fbx binds it"
        );
    }

    let far = longest * PLACE_TOLERANCE;
    let cells = Cells::new(&other.vertices, far);
    let vertices = own.vertices.iter().zip(&own.weights);
    let missing = vertices
        .filter(|(vertex, weights)| {
            !cells.near(vertex).any(|index| {
                distance(vertex, &other.vertices[index]) <= far
                    && is_same(weights, &other.weights[index])
            })
        })
        .count();
    ensure!(
        missing == 0,
        "{missing} of its {} vertices aren't where rbx-fbx has them, or aren't moved by the same bones",
        own.vertices.len()
    );
    Ok(())
}

fn distance(a: &Vec3, b: &Vec3) -> f64 {
    let offset = [0, 1, 2].map(|axis| a[axis] - b[axis]);
    dot(&offset, &offset).sqrt()
}

/// Points by the cell of a grid they're in, so that those near a point are
/// found without looking at every one.
struct Cells {
    side: f64,
    points: HashMap<[i64; 3], Vec<usize>>,
}

impl Cells {
    fn new(points: &[Vec3], side: f64) -> Self {
        let mut cells = Self {
            side,
            points: HashMap::new(),
        };
        for (index, point) in points.iter().enumerate() {
            let cell = cells.cell(point);
            cells.points.entry(cell).or_default().push(index);
        }
        cells
    }

    fn cell(&self, point: &Vec3) -> [i64; 3] {
        point.map(|value| (value / self.side).floor() as i64)
    }

    /// The points no further than a cell's side from `point`, among others.
    fn near(&self, point: &Vec3) -> impl Iterator<Item = usize> {
        let [x, y, z] = self.cell(point);
        (0..27).flat_map(move |at| {
            let cell = [x + at / 9 - 1, y + at / 3 % 3 - 1, z + at % 3 - 1];
            self.points.get(&cell).into_iter().flatten().copied()
        })
    }
}

/// Reads a mesh file of any version rbx-fbx does, its bounds taken to `size`,
/// by having it write an FBX of a part with that mesh: its readers aren't in
/// its API.
fn read_mesh(mesh: &[u8], size: [f32; 3]) -> anyhow::Result<Skin> {
    const URI: &str = "rbxassetid://1";
    const PART: &str = "asphalt_part";
    rbx_fbx::check_mesh(mesh)?;
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let [x, y, z] = size;
    let model = dom.insert(dom.root_ref(), InstanceBuilder::new("Model"));
    dom.insert(
        model,
        InstanceBuilder::new("MeshPart")
            .with_name(PART)
            .with_property("Size", Vector3::new(x, y, z))
            .with_property("MeshContent", Content::from_uri(URI)),
    );
    let mut assets = Assets::new();
    let key = AssetKey::Uri(URI.to_string());
    assets.0.insert(key, mesh.to_vec());
    let fbx = rbx_fbx::tree_to_fbx(&dom, &[model], &assets)?;

    // rbx-fbx turns a geometry to its part, which here isn't turned, and
    // Roblox's world is the file's by the same half turn as a geometry's.
    let mut skin = read_fbx(&Document::read(&fbx)?, PART)?.skin;
    for vertex in &mut skin.vertices {
        *vertex = mul_vec(&RBX_FBX_TURN, vertex);
    }
    for bound in skin.bones.values_mut() {
        bound.linear = mul(&ROBLOX_TURN, &bound.linear);
        bound.translation = mul_vec(&ROBLOX_TURN, &bound.translation);
    }
    Ok(skin)
}

/// The mesh Roblox should make of the mesh `name` in an FBX as it's uploaded,
/// its longest side taken to that of `size`.
fn read_uploaded(fbx: &[u8], name: &str, size: [f32; 3]) -> anyhow::Result<Skin> {
    let FbxSkin {
        mut skin,
        world,
        used,
    } = read_fbx(&Document::read(fbx)?, name)?;
    for vertex in &mut skin.vertices {
        *vertex = mul_vec(&ROBLOX_TURN, vertex);
    }
    let [low, high] = [f64::min as fn(f64, f64) -> f64, f64::max].map(|pick| {
        let vertices = used.iter().filter_map(|&index| skin.vertices.get(index));
        let corner = vertices
            .copied()
            .reduce(|a, b| [0, 1, 2].map(|axis| pick(a[axis], b[axis])));
        corner.unwrap_or_default()
    });
    let sides = [0, 1, 2].map(|axis| high[axis] - low[axis]);
    let longest = sides.into_iter().fold(0.0, f64::max);
    ensure!(longest > 0.0, "The mesh {name} has no size");
    let studs = f64::from(size.into_iter().fold(0.0, f32::max)) / longest;
    let in_part =
        |place: Vec3| [0, 1, 2].map(|axis| (place[axis] - (low[axis] + high[axis]) / 2.0) * studs);

    for vertex in &mut skin.vertices {
        *vertex = in_part(*vertex);
    }
    let world = world.with_context(|| format!("The mesh {name} isn't skinned to any bone"))?;
    let from_world = invert(&world);
    for bound in skin.bones.values_mut() {
        let on_geometry = place_in(&from_world, bound);
        bound.linear = rotation_of(&mul(&ROBLOX_TURN, &on_geometry.linear));
        bound.translation = in_part(mul_vec(&ROBLOX_TURN, &on_geometry.translation));
    }
    Ok(skin)
}

struct FbxSkin {
    /// Its vertices as its geometry has them, and its bones where they're
    /// bound in the file's world
    skin: Skin,
    /// Where its mesh is bound in the file's world, if it has a skin
    world: Option<Affine>,
    /// The vertices its faces use
    used: Vec<usize>,
}

/// Reads the skinned mesh `name` of an FBX.
fn read_fbx(document: &Document, name: &str) -> anyhow::Result<FbxSkin> {
    let models = read_models(document)?;
    let id = models
        .iter()
        .filter(|model| model.is_mesh && model.name == name);
    let id = id.filter_map(|model| model.geometry).next();
    let id = id.with_context(|| format!("The FBX has no mesh {name}"))?;
    let objects = document.node("Objects").context("The FBX has no Objects")?;
    let object = |id: i64| {
        objects
            .children
            .iter()
            .find(|node| object_id(node) == Some(id))
    };
    fn array<'n, 'a>(node: Option<&'n Node<'a>>, name: &str) -> Option<&'n Property<'a>> {
        node?.child(name)?.props.first()
    }

    let geometry = object(id);
    let vertices = array(geometry, "Vertices")
        .map(Property::numbers)
        .transpose()?;
    let vertices = vertices.flatten().context("A Geometry has no Vertices")?;
    let (vertices, _) = vertices.as_chunks::<3>();
    let corners = array(geometry, "PolygonVertexIndex")
        .map(Property::indices)
        .transpose()?;
    let corners = corners
        .flatten()
        .context("A Geometry has no PolygonVertexIndex")?;
    // Each polygon's last corner is stored as its bitwise not.
    let used = corners.into_iter().map(|at| if at < 0 { !at } else { at });

    let mut skin = Skin {
        vertices: vertices.to_vec(),
        weights: vec![Weights::new(); vertices.len()],
        bones: BTreeMap::new(),
    };
    let mut world = None;
    for cluster in read_clusters(document, &models) {
        if cluster.geometry != id {
            continue;
        }
        let node = object(cluster.id).context("The FBX has no such Cluster")?;
        let places = (matrix(node, "TransformLink")?, matrix(node, "Transform")?);
        let (Some(bone), (Some(link), Some(place))) = (cluster.bone, places) else {
            bail!("The FBX has a Cluster without its bone or its place at bind");
        };
        world = Some(place_in(&link, &place));
        // One without these moves nothing.
        let (Some(points), Some(weights)) =
            (array(Some(node), "Indexes"), array(Some(node), "Weights"))
        else {
            continue;
        };
        let (Some(points), Some(weights)) = (points.indices()?, weights.numbers()?) else {
            bail!("The FBX has a Cluster that can't be read");
        };
        let name = &models[bone].name;
        for (point, weight) in points.into_iter().zip(weights) {
            let vertex = skin.weights.get_mut(usize::try_from(point)?);
            let vertex = vertex.context("The FBX has a Cluster of no vertex")?;
            // Less than a mesh file holds is nothing.
            if weight > 0.5 / 255.0 {
                *vertex.entry(name.clone()).or_default() += weight;
                skin.bones.insert(name.clone(), link);
            }
        }
    }
    Ok(FbxSkin {
        skin,
        world,
        used: used.map(usize::try_from).collect::<Result<_, _>>()?,
    })
}
