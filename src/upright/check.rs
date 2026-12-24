//! Checks that a mesh of an FBX with skins is the one rbx-fbx made: its
//! vertices, how much each bone moves each, and where each bone is bound.
//! Roblox draws a skinned mesh by how far the model's `Bone`s are from where
//! its bones are bound, so one bound elsewhere shows bent.
//!
//! What Roblox should make of an FBX is checked before it's uploaded, and what
//! it made after.

use super::{
    skinned::{read_clusters, worlds},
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

/// A mesh, skinned or not, in the space of a part it fills.
struct Skin {
    vertices: Vec<Vec3>,
    weights: Vec<Weights>,
    /// Where each bone that moves a vertex is bound
    bones: BTreeMap<String, Affine>,
}

/// Fails if Roblox shouldn't make the mesh `own` of the mesh `name` in an FBX
/// with skins as it's uploaded, by the rule in `skinned`.
pub fn check_uploaded_mesh(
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

/// Fails if `roblox`, the file of the mesh Roblox made of `own`, isn't the same
/// mesh, but for a scale. Both are of a part of the Size `size`. Roblox's can
/// have more bones that move nothing, as it has every bone above those of its
/// skin.
pub fn check_mesh(own: &[u8], roblox: &[u8], size: [f32; 3]) -> anyhow::Result<()> {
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

    ensure!(
        own.bones.is_empty() || !other.bones.is_empty(),
        "it isn't skinned to any bone"
    );
    ensure!(
        !own.bones.is_empty() || other.bones.is_empty(),
        "it's skinned, which rbx-fbx's isn't"
    );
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

    Ok(read_fbx(&Document::read(&fbx)?, PART)?.0)
}

/// The mesh Roblox should make of the mesh `name` in an FBX as it's uploaded,
/// its longest side taken to that of `size`.
fn read_uploaded(fbx: &[u8], name: &str, size: [f32; 3]) -> anyhow::Result<Skin> {
    let (mut skin, used) = read_fbx(&Document::read(fbx)?, name)?;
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
    for bound in skin.bones.values_mut() {
        // Roblox turns a bone's own axes too, which rbx-fbx doesn't.
        bound.linear = mul(&bound.linear, &ROBLOX_TURN);
        bound.translation = in_part(bound.translation);
    }
    Ok(skin)
}

/// Reads the mesh `name` of an FBX, in the file's world by the half turn that
/// both rbx-fbx and Roblox take it to Roblox's by, and which of its vertices
/// its faces use.
fn read_fbx(document: &Document, name: &str) -> anyhow::Result<(Skin, Vec<usize>)> {
    let models = read_models(document)?;
    let mesh = models.iter().zip(worlds(&models)?);
    let (id, world) = mesh
        .filter(|(model, _)| model.is_mesh && model.name == name)
        .find_map(|(model, world)| Some((model.geometry?, world)))
        .with_context(|| format!("The FBX has no mesh {name}"))?;
    let turned = |place: &Affine| Affine {
        linear: mul(&ROBLOX_TURN, &place.linear),
        translation: mul_vec(&ROBLOX_TURN, &place.translation),
    };
    let world = turned(&world);
    let in_world = |vertex: &Vec3| {
        let moved = mul_vec(&world.linear, vertex);
        [0, 1, 2].map(|axis| moved[axis] + world.translation[axis])
    };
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
        vertices: vertices.iter().map(in_world).collect(),
        weights: vec![Weights::new(); vertices.len()],
        bones: BTreeMap::new(),
    };
    for cluster in read_clusters(document, &models) {
        if cluster.geometry != id {
            continue;
        }
        let node = object(cluster.id).context("The FBX has no such Cluster")?;
        let (Some(bone), Some(link)) = (cluster.bone, matrix(node, "TransformLink")?) else {
            bail!("The FBX has a Cluster without its bone or its place at bind");
        };
        let mut bound = turned(&link);
        bound.linear = rotation_of(&bound.linear);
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
                skin.bones.insert(name.clone(), bound);
            }
        }
    }
    let used = used.map(usize::try_from).collect::<Result<_, _>>()?;
    Ok((skin, used))
}
