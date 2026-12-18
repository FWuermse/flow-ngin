use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;

use super::{asset_extension, obj, texture::load_binary};
use crate::data_structures::model::ModelVertex;

/// An RGBA8 image, row by row from the top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl CpuImage {
    pub fn decode(data: &[u8]) -> Result<Self> {
        let image = image::load_from_memory(data)?.to_rgba8();
        Ok(Self {
            width: image.width(),
            height: image.height(),
            rgba: image.into_raw(),
        })
    }
}

/// One mesh (a glTF primitive, an OBJ object) with its material.
#[derive(Clone, Debug)]
pub struct CpuMesh {
    /// The material's name (`""` if it has none).
    pub material: String,
    /// Positions and normals in the file's model space; texture coordinates with v pointing down
    /// the image (row 0 at v = 0), as glTF has them (OBJ's are flipped to match).
    pub vertices: Vec<ModelVertex>,
    /// Three indices per triangle.
    pub indices: Vec<u32>,
    pub base_color: Option<CpuImage>,
    /// The material's base colour factor (linear RGBA; for OBJ the diffuse colour).
    pub color: [f32; 4],
}

/// Bytes of the files a model refers to, by path relative to the asset folder.
pub type ModelFiles = HashMap<String, Vec<u8>>;

/// The original entry bytes are available under the exact key `path`.
pub async fn load_model_files(path: &str) -> Result<ModelFiles> {
    let mut files = ModelFiles::new();
    let entry = load_binary(path)
        .await
        .with_context(|| format!("loading {path}"))?;
    let mut dependencies: Vec<String> = Vec::new();
    if asset_extension(path) == "obj" {
        let text = String::from_utf8_lossy(&entry);
        for library in directives(&text, "mtllib") {
            let library = resolve(path, &library)?;
            let mtl = load_binary(&library)
                .await
                .with_context(|| format!("loading {library}"))?;
            for texture in directives(&String::from_utf8_lossy(&mtl), "map_Kd") {
                dependencies.push(resolve(&library, obj::mtl_texture_path(&texture))?);
            }
            files.insert(library, mtl);
        }
    } else {
        let gltf = gltf::Gltf::from_slice(&entry)?;
        let buffers = gltf.buffers().filter_map(|b| match b.source() {
            gltf::buffer::Source::Uri(uri) => Some(uri.to_owned()),
            gltf::buffer::Source::Bin => None,
        });
        let images = gltf.images().filter_map(|i| match i.source() {
            gltf::image::Source::Uri { uri, .. } => Some(uri.to_owned()),
            gltf::image::Source::View { .. } => None,
        });
        for uri in buffers
            .chain(images)
            .filter(|uri| !uri.starts_with("data:"))
        {
            dependencies.push(resolve(path, &uri)?);
        }
    }
    for dependency in dependencies {
        if files.contains_key(&dependency) {
            continue;
        }
        let data = load_binary(&dependency)
            .await
            .with_context(|| format!("loading {dependency}"))?;
        files.insert(dependency, data);
    }
    files.insert(path.to_owned(), entry);
    Ok(files)
}

/// Applies node transforms to the vertices and returns meshes in model space.
pub async fn load_cpu_meshes(path: &str) -> Result<Vec<CpuMesh>> {
    let files = load_model_files(path).await?;
    cpu_meshes_from_files(path, &files)
}

pub async fn load_cpu_image(path: &str) -> Result<CpuImage> {
    let data = load_binary(path)
        .await
        .with_context(|| format!("loading {path}"))?;
    CpuImage::decode(&data).with_context(|| format!("decoding {path}"))
}

pub fn cpu_meshes_from_files(entry: &str, files: &ModelFiles) -> Result<Vec<CpuMesh>> {
    let meshes = match asset_extension(entry).as_str() {
        "obj" => obj::cpu_meshes(entry, files)?,
        "glb" | "gltf" => super::gltf::cpu_meshes(entry, files)?,
        _ => bail!("Unsupported model format: {entry}"),
    };
    ensure!(!meshes.is_empty(), "{entry} contains no meshes");
    Ok(meshes)
}

fn directives(text: &str, keyword: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix(keyword))
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map(|rest| rest.trim().to_owned())
        .filter(|rest| !rest.is_empty())
        .collect()
}

fn decode_uri(uri: &str) -> Result<Vec<u8>> {
    if let Some(data) = uri.strip_prefix("data:") {
        let (meta, value) = data
            .split_once(',')
            .ok_or_else(|| anyhow!("Invalid data URI"))?;
        if meta.ends_with(";base64") {
            return Ok(base64::engine::general_purpose::STANDARD.decode(value)?);
        }
        return percent_decode(value);
    }
    bail!("Not an embedded URI")
}

fn percent_decode(s: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let a = bytes.next().ok_or_else(|| anyhow!("Invalid escaped URI"))?;
            let b = bytes.next().ok_or_else(|| anyhow!("Invalid escaped URI"))?;
            out.push(u8::from_str_radix(std::str::from_utf8(&[a, b])?, 16)?);
        } else {
            out.push(b);
        }
    }
    Ok(out)
}

/// `uri` relative to the file `base`, as a path within the asset folder.
pub(super) fn resolve(base: &str, uri: &str) -> Result<String> {
    let uri = String::from_utf8(percent_decode(uri)?)?.replace('\\', "/");
    ensure!(
        !uri.starts_with('/') && !uri.contains(':'),
        "Only selected local resources are supported: {uri}"
    );
    let parent = base.rsplit_once('/').map_or("", |(p, _)| p);
    let joined = format!("{parent}/{uri}");
    let mut parts = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                ensure!(
                    parts.pop().is_some(),
                    "Resource escapes selected folder: {uri}"
                );
            }
            p => parts.push(p),
        }
    }
    Ok(parts.join("/"))
}

pub(super) fn bytes(files: &ModelFiles, base: &str, uri: &str) -> Result<Vec<u8>> {
    if uri.starts_with("data:") {
        return decode_uri(uri);
    }
    let path = resolve(base, uri)?;
    if let Some(data) = files.get(&path) {
        return Ok(data.clone());
    }
    // Multi-file browser selection has filenames but no directories. Only accept
    // an unambiguous basename; folder import retains the full relative paths.
    let name = path.rsplit('/').next().unwrap_or(&path);
    let mut matches = files
        .iter()
        .filter(|(p, _)| p.rsplit('/').next() == Some(name));
    match (matches.next(), matches.next()) {
        (Some((_, data)), None) => Ok(data.clone()),
        _ => bail!("Missing or ambiguous resource '{path}'; select its containing folder"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn selected_resources_are_relative_and_unambiguous() {
        let files = HashMap::from([
            ("models/textures/a.bin".into(), vec![1]),
            ("other/a.bin".into(), vec![2]),
        ]);
        assert_eq!(
            bytes(&files, "models/sub/model.gltf", "../textures/a.bin").unwrap(),
            vec![1]
        );
        assert!(bytes(&files, "missing/model.gltf", "a.bin").is_err());
        assert!(bytes(&files, "model.gltf", "../a.bin").is_err());
        assert_eq!(
            bytes(
                &files,
                "model.gltf",
                "data:application/octet-stream;base64,AQID"
            )
            .unwrap(),
            vec![1, 2, 3]
        );
    }

    /// A 2 × 2 PNG: red, green / blue, transparent.
    fn png() -> Vec<u8> {
        let mut out = Vec::new();
        let image = image::RgbaImage::from_raw(
            2,
            2,
            vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 0, 0, 0, 0],
        )
        .expect("2 × 2");
        image
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encodes");
        out
    }

    #[test]
    fn obj_meshes_keep_their_materials_and_textures() {
        let obj = "mtllib materials/tree.mtl\n\
            v 0 0 0\nv 1 0 0\nv 0 2 0\nv 0 3 0\nv 1 3 0\nv 0 4 0\n\
            vt 0 0\nvt 1 0\nvt 0 1\n\
            o trunk\nusemtl bark\nf 1/1 2/2 3/3\n\
            o leaves\nusemtl leaf\nf 4/1 5/2 6/3\n";
        let mtl = "newmtl bark\nKd 0.4 0.3 0.2\nnewmtl leaf\nKd 1 1 1\nmap_Kd textures/leaf.png\n";
        let files = ModelFiles::from([
            ("trees/tree.obj".to_owned(), obj.as_bytes().to_vec()),
            (
                "trees/materials/tree.mtl".to_owned(),
                mtl.as_bytes().to_vec(),
            ),
            ("trees/materials/textures/leaf.png".to_owned(), png()),
        ]);
        let meshes = cpu_meshes_from_files("trees/tree.obj", &files).expect("loads");
        assert_eq!(meshes.len(), 2);
        let (bark, leaves) = (&meshes[0], &meshes[1]);
        assert_eq!(
            (bark.material.as_str(), leaves.material.as_str()),
            ("bark", "leaf")
        );
        assert_eq!(bark.color, [0.4, 0.3, 0.2, 1.0]);
        assert!(bark.base_color.is_none());
        let texture = leaves.base_color.as_ref().expect("leaf texture");
        assert_eq!((texture.width, texture.height), (2, 2));
        assert_eq!(&texture.rgba[12..16], &[0, 0, 0, 0]);
        assert_eq!(leaves.indices.len(), 3);
        assert_eq!(
            leaves
                .vertices
                .iter()
                .map(|v| v.position[1])
                .fold(0.0, f32::max),
            4.0
        );
        // OBJ's v points up the image; flipped so v = 0 is the top row.
        assert_eq!(leaves.vertices[0].tex_coords, [0.0, 1.0]);
        assert_eq!(
            directives("mtllib a.mtl\n  map_Kd -s 1 1 1 t.png\nmtllibx b", "mtllib"),
            ["a.mtl"]
        );
    }

    #[test]
    fn gltf_nodes_transform_their_meshes() {
        let positions: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let bytes: Vec<u8> = positions.iter().flat_map(|f| f.to_le_bytes()).collect();
        use base64::Engine;
        let uri = format!(
            "data:application/octet-stream;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        );
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],
            "nodes":[{{"mesh":0,"translation":[0,5,0],"scale":[2,2,2]}}],
            "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"material":0}}]}}],
            "materials":[{{"name":"leaf","pbrMetallicRoughness":{{"baseColorFactor":[0.1,0.5,0.2,1]}}}}],
            "buffers":[{{"byteLength":36,"uri":"{uri}"}}],
            "bufferViews":[{{"buffer":0,"byteLength":36}}],
            "accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}}]}}"#
        );
        // The binary form stores the same positions in the GLB's BIN chunk.
        let binary_json = json.replace(&format!(r#","uri":"{uri}""#), "");
        let glb = gltf::binary::Glb {
            header: gltf::binary::Header {
                magic: *b"glTF",
                version: 2,
                length: 0, // to_vec computes the padded length.
            },
            json: binary_json.as_bytes().into(),
            bin: Some(bytes.into()),
        }
        .to_vec()
        .unwrap();
        let files = ModelFiles::from([
            ("tree.gltf".to_owned(), json.into_bytes()),
            ("tree.GLB".to_owned(), glb),
        ]);
        let meshes = cpu_meshes_from_files("tree.gltf", &files).expect("loads");
        assert_eq!(meshes.len(), 1);
        let mesh = &meshes[0];
        assert_eq!(mesh.material, "leaf");
        assert_eq!(mesh.color, [0.1, 0.5, 0.2, 1.0]);
        assert_eq!(mesh.indices, [0, 1, 2]);
        assert_eq!(mesh.vertices[1].position, [2.0, 5.0, 0.0]);
        assert_eq!(mesh.vertices[2].position, [0.0, 7.0, 0.0]);

        let binary = cpu_meshes_from_files("tree.GLB", &files).expect("loads binary glTF");
        assert_eq!(binary.len(), 1);
        assert_eq!(binary[0].material, mesh.material);
        assert_eq!(binary[0].indices, mesh.indices);
        assert_eq!(binary[0].vertices.len(), mesh.vertices.len());
        for (a, b) in binary[0].vertices.iter().zip(&mesh.vertices) {
            assert_eq!(a.position, b.position);
        }
    }
}
