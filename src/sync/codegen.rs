use crate::{asset::AssetRef, config};
use anyhow::bail;
use relative_path::{RelativePath, RelativePathBuf};
use std::{collections::BTreeMap, path::Path};

pub enum Node {
    Table(BTreeMap<String, Node>),
    String(String),
    Content(String),
    #[allow(dead_code)]
    Number(u64),
    /// An instance in the local folder, by the names from the folder down,
    /// with what `cloud` would generate for it, used outside Studio
    Instance {
        path: Vec<String>,
        type_name: &'static str,
        uploaded: Option<Box<Node>>,
    },
    /// A file in Studio's content folder, with what `cloud` would generate
    /// for it, used outside Studio
    ContentFile {
        local: Box<Node>,
        uploaded: Option<Box<Node>>,
    },
}

pub enum Language {
    TypeScript,
    Luau,
}

pub type NodeSource = BTreeMap<RelativePathBuf, AssetRef>;

pub fn create_node(source: &NodeSource, config: &config::Codegen) -> Node {
    let mut root = Node::Table(BTreeMap::new());

    let id_node = |value: &AssetRef| {
        if config.content {
            Node::Content(value.to_string())
        } else {
            Node::String(value.to_string())
        }
    };

    for (path, value) in source {
        let value = match value {
            AssetRef::Local(instance) => Node::Instance {
                path: instance_path(&instance.path),
                type_name: instance.type_name,
                uploaded: instance
                    .asset_id
                    .map(|id| Box::new(id_node(&AssetRef::Cloud(id)))),
            },
            AssetRef::Content(file) => Node::ContentFile {
                local: Box::new(id_node(value)),
                uploaded: file
                    .asset_id
                    .map(|id| Box::new(id_node(&AssetRef::Cloud(id)))),
            },
            AssetRef::Cloud(_) => id_node(value),
        };

        match config.style {
            config::CodegenStyle::Nested => {
                let components = normalize_path_components(path, config.strip_extensions);
                insert_nested(&mut root, &components, value);
            }
            config::CodegenStyle::Flat => {
                let key = normalize_path_string(path, config.strip_extensions);
                insert_flat(&mut root, &key, value);
            }
        }
    }

    root
}

/// The names of the instances Rojo serves a file as, from the folder down.
fn instance_path(path: &RelativePath) -> Vec<String> {
    let mut names: Vec<String> = path
        .parent()
        .into_iter()
        .flat_map(|parent| parent.iter())
        .map(str::to_string)
        .collect();
    names.extend(path.file_stem().map(str::to_string));
    names
}

fn normalize_path_components(path: &RelativePath, strip_extensions: bool) -> Vec<String> {
    let mut components: Vec<String> = Vec::new();
    let total_components = path.iter().count();

    for (i, comp) in path.iter().enumerate() {
        if i == total_components - 1 && strip_extensions {
            let as_path = Path::new(comp);
            if let Some(stem) = as_path.file_stem() {
                components.push(stem.to_string_lossy().to_string());
                continue;
            }
        }
        components.push(comp.to_string());
    }
    components
}

fn normalize_path_string(path: &RelativePath, strip_extensions: bool) -> String {
    if strip_extensions
        && let (Some(file_name), Some(parent)) = (path.file_name(), path.parent())
        && let Some(stem) = Path::new(file_name).file_stem()
    {
        let parent_str = parent.to_string();
        return if parent_str.is_empty() || parent_str == "." {
            stem.to_string_lossy().to_string()
        } else {
            format!("{}/{}", parent_str, stem.to_string_lossy())
        };
    }
    path.to_string()
}

fn insert_flat(node: &mut Node, key: &str, value: Node) {
    match node {
        Node::Table(map) => {
            map.insert(key.into(), value);
        }
        _ => {
            *node = Node::Table(BTreeMap::new());
            if let Node::Table(map) = node {
                map.insert(key.into(), value);
            }
        }
    }
}

fn insert_nested(node: &mut Node, components: &[String], value: Node) {
    if !matches!(node, Node::Table(_)) {
        *node = Node::Table(BTreeMap::new());
    }

    if components.is_empty() {
        return;
    }

    if let Node::Table(map) = node {
        let component = &components[0];

        if components.len() == 1 {
            map.insert(component.clone(), value);
        } else {
            let next_node = map
                .entry(component.clone())
                .or_insert_with(|| Node::Table(BTreeMap::new()));

            if !matches!(next_node, Node::Table(_)) {
                *next_node = Node::Table(BTreeMap::new());
            }

            insert_nested(next_node, &components[1..], value);
        }
    }
}

/// `local_root` is a Luau expression for the local folder, which instance
/// nodes are found in.
pub fn generate_code(
    lang: Language,
    name: &str,
    node: &Node,
    local_root: Option<&str>,
) -> anyhow::Result<String> {
    if !matches!(node, Node::Table(_)) {
        bail!("Root node must be a Table");
    }

    Ok(match lang {
        Language::TypeScript => generate_typescript(name, node),
        Language::Luau => {
            let local_root = match local_root {
                Some(local_root) => Some(local_root),
                None if has_instance(node) => bail!("Instances need a local folder"),
                None => None,
            };
            generate_luau(name, node, local_root)
        }
    })
}

fn has_instance(node: &Node) -> bool {
    match node {
        Node::Table(map) => map.values().any(has_instance),
        Node::Instance { .. } => true,
        _ => false,
    }
}

fn uses_is_studio(node: &Node) -> bool {
    match node {
        Node::Table(map) => map.values().any(uses_is_studio),
        Node::Instance { uploaded, .. } | Node::ContentFile { uploaded, .. } => uploaded.is_some(),
        _ => false,
    }
}

fn generate_typescript(name: &str, node: &Node) -> String {
    let body = generate_ts_node(node, 0);
    format!(
        "// This file is automatically @generated by Asphalt.\n// It is not intended for manual editing.\ndeclare const {name}: {body}\n\nexport = {name}"
    )
}

fn generate_ts_node(node: &Node, indent: usize) -> String {
    match node {
        Node::Table(map) => {
            let mut result = String::from("{\n");
            for (k, v) in map {
                result.push_str(&"\t".repeat(indent + 1));
                let k = if is_valid_identifier(k) {
                    k.clone()
                } else {
                    format!("\"{k}\"")
                };
                result.push_str(&k);
                result.push_str(": ");
                result.push_str(&generate_ts_node(v, indent + 1));
                result.push('\n');
            }
            result.push_str(&"\t".repeat(indent));
            result.push('}');
            result
        }
        Node::String(_) => "string".to_string(),
        Node::Content(_) => "Content".to_string(),
        Node::Number(_) => "number".to_string(),
        Node::ContentFile { local, .. } => generate_ts_node(local, indent),
        Node::Instance {
            type_name,
            uploaded,
            ..
        } => match uploaded {
            Some(uploaded) => format!("{type_name} | {}", generate_ts_node(uploaded, indent)),
            None => type_name.to_string(),
        },
    }
}

fn generate_luau(name: &str, node: &Node, local_root: Option<&str>) -> String {
    let body = generate_luau_node(node, 0);
    let is_studio = if uses_is_studio(node) {
        "local is_studio = game:GetService(\"RunService\"):IsStudio()\n\n"
    } else {
        ""
    };
    // find looks for the folder on each call, not when the module loads, so
    // outside Studio a module whose instances were all uploaded never waits.
    let find = match local_root.filter(|_| has_instance(node)) {
        Some(local_root) => format!(
            "local function find(path: {{ string }}): Instance\n\tlocal instance: Instance = {local_root}\n\tfor _, name in path do\n\t\tinstance = instance:WaitForChild(name)\n\tend\n\treturn instance\nend\n\n"
        ),
        None => String::new(),
    };
    format!(
        "-- This file is automatically @generated by Asphalt.\n-- It is not intended for manual editing.\n{is_studio}{find}local {name} = {body}\n\nreturn {name}"
    )
}

fn generate_luau_node(node: &Node, indent: usize) -> String {
    match node {
        Node::Table(map) => {
            let mut result = String::from("{\n");
            for (k, v) in map {
                result.push_str(&"\t".repeat(indent + 1));
                let k = if is_valid_identifier(k) {
                    k.clone()
                } else {
                    format!("[\"{k}\"]")
                };
                result.push_str(&k);
                result.push_str(" = ");
                result.push_str(&generate_luau_node(v, indent + 1));
                result.push_str(",\n");
            }
            result.push_str(&"\t".repeat(indent));
            result.push('}');
            result
        }
        Node::String(s) => format!("\"{s}\""),
        Node::Content(s) => format!("Content.fromUri(\"{s}\")"),
        Node::Number(n) => format!("{n}"),
        Node::ContentFile { local, uploaded } => {
            let local = generate_luau_node(local, indent);
            match uploaded {
                Some(uploaded) => format!(
                    "if is_studio then {local} else {}",
                    generate_luau_node(uploaded, indent)
                ),
                None => local,
            }
        }
        Node::Instance {
            path,
            type_name,
            uploaded,
        } => {
            let names: Vec<String> = path.iter().map(|name| luau_string(name)).collect();
            let find = format!("find({{ {} }}) :: {type_name}", names.join(", "));
            match uploaded {
                Some(uploaded) => format!(
                    "if is_studio then {find} else {}",
                    generate_luau_node(uploaded, indent)
                ),
                None => find,
            }
        }
    }
}

/// A Luau string literal. Rust's escapes for a string are all valid in Luau.
pub fn luau_string(value: &str) -> String {
    format!("{value:?}")
}

fn is_valid_ident_char_start(value: char) -> bool {
    value.is_ascii_alphabetic() || value == '_'
}

fn is_valid_ident_char(value: char) -> bool {
    value.is_ascii_alphanumeric() || value == '_'
}

fn is_valid_identifier(value: &str) -> bool {
    let mut chars = value.chars();

    match chars.next() {
        Some(first) => {
            if !is_valid_ident_char_start(first) {
                return false;
            }
        }
        None => return false,
    }

    chars.all(is_valid_ident_char)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_node() -> Node {
        let mut inner_map = BTreeMap::new();
        inner_map.insert("foo".to_string(), Node::String("bar".to_string()));
        inner_map.insert("baz".to_string(), Node::Number(42));
        let inner_node = Node::Table(inner_map);

        let mut root_inner = BTreeMap::new();
        root_inner.insert("qux".to_string(), inner_node);
        root_inner.insert("fred".to_string(), Node::String("world".to_string()));
        root_inner.insert("waldo".to_string(), Node::Content("garply".to_string()));

        Node::Table(root_inner)
    }

    #[test]
    fn test_typescript_codegen() {
        let root_node = make_test_node();
        let code = generate_code(Language::TypeScript, "name", &root_node, None).unwrap();
        insta::assert_snapshot!(code);
    }

    #[test]
    fn test_luau_codegen() {
        let root_node = make_test_node();
        let code = generate_code(Language::Luau, "name", &root_node, None).unwrap();
        insta::assert_snapshot!(code);
    }

    fn make_local_node() -> Node {
        make_local_node_with(&config::Codegen {
            style: config::CodegenStyle::Nested,
            strip_extensions: true,
            ..Default::default()
        })
    }

    fn make_local_node_with(config: &config::Codegen) -> Node {
        let mut source = NodeSource::new();
        source.insert(
            RelativePathBuf::from("watch/prime.fbx"),
            AssetRef::Local(crate::asset::LocalInstance {
                path: RelativePathBuf::from("watch/prime.rbxm"),
                type_name: "KeyframeSequence",
                asset_id: Some(5678),
            }),
        );
        source.insert(
            RelativePathBuf::from("forms/hero.rbxmx"),
            AssetRef::Local(crate::asset::LocalInstance {
                path: RelativePathBuf::from("forms/hero.rbxm"),
                type_name: "Model",
                asset_id: None,
            }),
        );
        source.insert(
            RelativePathBuf::from("sounds/hit.ogg"),
            AssetRef::Cloud(1234),
        );
        source.insert(
            RelativePathBuf::from("images/icon.png"),
            AssetRef::Content(crate::asset::ContentFile {
                file: RelativePathBuf::from("aa11.png"),
                uri: ".asphalt-game-1234abcd/aa11.png".to_string(),
                asset_id: Some(4321),
            }),
        );
        source.insert(
            RelativePathBuf::from("images/new.png"),
            AssetRef::Content(crate::asset::ContentFile {
                file: RelativePathBuf::from("bb22.png"),
                uri: ".asphalt-game-1234abcd/bb22.png".to_string(),
                asset_id: None,
            }),
        );

        create_node(&source, config)
    }

    #[test]
    fn test_luau_local_codegen() {
        let code = generate_code(
            Language::Luau,
            "assets",
            &make_local_node(),
            Some("(script.Parent :: Instance):WaitForChild(\"assets_local\")"),
        )
        .unwrap();
        insta::assert_snapshot!(code);
    }

    #[test]
    fn test_typescript_local_codegen() {
        let code = generate_code(Language::TypeScript, "assets", &make_local_node(), None).unwrap();
        insta::assert_snapshot!(code);
    }

    #[test]
    fn test_local_codegen_falls_back_to_content() {
        let node = make_local_node_with(&config::Codegen {
            style: config::CodegenStyle::Nested,
            strip_extensions: true,
            content: true,
            ..Default::default()
        });
        let luau = generate_code(Language::Luau, "assets", &node, Some("script")).unwrap();
        assert!(luau.contains(
            "prime = if is_studio then find({ \"watch\", \"prime\" }) :: KeyframeSequence else Content.fromUri(\"rbxassetid://5678\"),"
        ));
        let typescript = generate_code(Language::TypeScript, "assets", &node, None).unwrap();
        assert!(typescript.contains("prime: KeyframeSequence | Content"));
        assert!(luau.contains(
            "icon = if is_studio then Content.fromUri(\"rbxasset://.asphalt-game-1234abcd/aa11.png\") else Content.fromUri(\"rbxassetid://4321\"),"
        ));
        assert!(
            luau.contains("new = Content.fromUri(\"rbxasset://.asphalt-game-1234abcd/bb22.png\"),")
        );
        assert!(typescript.contains("icon: Content"));
    }

    #[test]
    fn test_content_file_without_an_id_needs_no_studio_check() {
        let mut source = NodeSource::new();
        source.insert(
            RelativePathBuf::from("new.png"),
            AssetRef::Content(crate::asset::ContentFile {
                file: RelativePathBuf::from("bb22.png"),
                uri: ".asphalt-game-1234abcd/bb22.png".to_string(),
                asset_id: None,
            }),
        );
        let node = create_node(&source, &config::Codegen::default());
        let luau = generate_code(Language::Luau, "assets", &node, None).unwrap();
        assert!(!luau.contains("is_studio"));
        assert!(luau.contains("rbxasset://.asphalt-game-1234abcd/bb22.png"));
    }

    #[test]
    fn test_luau_local_codegen_without_ids_needs_no_studio_check() {
        let mut source = NodeSource::new();
        source.insert(
            RelativePathBuf::from("forms/hero.rbxmx"),
            AssetRef::Local(crate::asset::LocalInstance {
                path: RelativePathBuf::from("forms/hero.rbxm"),
                type_name: "Model",
                asset_id: None,
            }),
        );
        let node = create_node(&source, &config::Codegen::default());
        let luau = generate_code(Language::Luau, "assets", &node, Some("script")).unwrap();
        assert!(!luau.contains("is_studio"));
        assert!(luau.contains("find({ \"forms\", \"hero\" }) :: Model,"));
    }

    #[test]
    fn test_luau_instances_need_a_local_root() {
        assert!(generate_code(Language::Luau, "assets", &make_local_node(), None).is_err());
    }

    #[test]
    fn test_instance_path_drops_the_extension() {
        assert_eq!(
            instance_path(RelativePath::new("a/b/prime.rbxm")),
            vec!["a", "b", "prime"]
        );
        assert_eq!(
            instance_path(RelativePath::new("prime.rbxm")),
            vec!["prime"]
        );
    }
}
