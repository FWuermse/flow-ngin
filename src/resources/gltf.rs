use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, ensure};
use cgmath::{Matrix, Matrix3, Matrix4, SquareMatrix, Vector3, Vector4};

use super::{
    CpuImage, CpuMesh, ModelFiles,
    animation::Keyframes,
    background_load, default_material,
    model_files::bytes,
    texture::{diffuse_normal_layout, load_binary, load_texture},
};
use crate::{
    data_structures::{
        model::{self, ModelVertex},
        scene_graph::{AnimationClip, ContainerNode, SceneNode, to_scene_node},
        texture::Texture,
    },
    pick::PickId,
};

/// Loads both `.gltf` and `.glb` scenes with animations.
pub async fn load_model_gltf(
    id: impl Into<PickId>,
    file_name: &str,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> anyhow::Result<Box<dyn SceneNode + Send>> {
    let id = id.into();
    let (file_name, device, queue) = (file_name.to_owned(), device.clone(), queue.clone());
    background_load(async move { load_model_gltf_inner(id, &file_name, &device, &queue).await })
        .await
}

async fn load_model_gltf_inner(
    id: PickId,
    file_name: &str,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> anyhow::Result<Box<dyn SceneNode + Send>> {
    let mut gltf = gltf::Gltf::from_slice(&load_binary(file_name).await?)?;
    let mut buffer_data = Vec::new();
    let mut blob = gltf.blob.take();
    for buffer in gltf.buffers() {
        let data = match buffer.source() {
            gltf::buffer::Source::Bin => blob.take().context("Missing GLB buffer")?,
            gltf::buffer::Source::Uri(uri) => load_binary(uri).await?,
        };
        buffer_data.push(data);
    }
    validate_buffers(&gltf, &buffer_data)?;

    let animations = animations(&gltf, &buffer_data);
    let layout = diffuse_normal_layout(device);
    let mut materials = Vec::new();
    for material in gltf.materials() {
        let pbr = material.pbr_metallic_roughness();
        let diffuse_texture = match pbr.base_color_texture() {
            Some(t) => {
                load_image(
                    t.texture().source(),
                    false,
                    &buffer_data,
                    file_name,
                    device,
                    queue,
                )
                .await?
            }
            None => Texture::from_linear_color(pbr.base_color_factor(), device, queue),
        };
        let normal_texture = match material.normal_texture() {
            Some(t) => {
                load_image(
                    t.texture().source(),
                    true,
                    &buffer_data,
                    file_name,
                    device,
                    queue,
                )
                .await?
            }
            None => Texture::create_default_normal_map(2, 2, device, queue),
        };
        let name = format!("{}.gltf", file_name);
        let name = name.as_str();
        if let Ok(material) =
            model::Material::new(device, name, diffuse_texture, normal_texture, &layout)
        {
            materials.push(material);
        } else {
            log::warn!("Failed to create material for gltf ({})", file_name);
        }
    }

    materials.push(default_material(device, queue)?);
    let mut models = Vec::new();

    for scene in gltf.scenes() {
        for node in scene.nodes() {
            let model = to_scene_node(id, node, &buffer_data, device, &materials, &animations);
            models.push(model);
        }
    }

    let mut root_node = if models.len() == 1 {
        models.into_iter().next().unwrap()
    } else {
        let mut root_node = ContainerNode::new(1, Vec::new());
        root_node.children = models;
        Box::new(root_node)
    };
    root_node.update_world_transform_all();

    Ok(root_node)
}

fn animations(gltf: &gltf::Gltf, buffers: &[Vec<u8>]) -> HashMap<usize, Vec<AnimationClip>> {
    use gltf::animation::util::ReadOutputs;

    let mut clips: HashMap<usize, Vec<AnimationClip>> = HashMap::new();
    for animation in gltf.animations() {
        for channel in animation.channels() {
            let reader = channel.reader(|buffer| Some(buffers[buffer.index()].as_slice()));
            let timestamps = match reader.read_inputs() {
                Some(gltf::accessor::Iter::Standard(times)) => times.collect(),
                _ => Vec::new(),
            };
            let keyframes = match reader.read_outputs() {
                Some(ReadOutputs::Translations(values)) => {
                    Keyframes::Translation(values.map(Into::into).collect())
                }
                Some(ReadOutputs::Rotations(values)) => {
                    Keyframes::Rotation(values.into_f32().map(Into::into).collect())
                }
                Some(ReadOutputs::Scales(values)) => {
                    Keyframes::Scale(values.map(Into::into).collect())
                }
                Some(ReadOutputs::MorphTargetWeights(_)) | None => Keyframes::Other,
            };
            let node = channel.target().node().index();
            clips.entry(node).or_default().push(AnimationClip {
                name: animation.name().unwrap_or("Default").to_owned(),
                keyframes,
                timestamps,
            });
        }
    }
    clips
}

async fn load_image(
    image: gltf::Image<'_>,
    normal: bool,
    buffers: &[Vec<u8>],
    label: &str,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> Result<Texture> {
    match image.source() {
        gltf::image::Source::View { view, mime_type } => Texture::from_bytes(
            device,
            queue,
            &buffers[view.buffer().index()][view.offset()..view.offset() + view.length()],
            label,
            mime_type.rsplit('/').next(),
            normal,
        ),
        gltf::image::Source::Uri { uri, mime_type } => {
            let format = mime_type.and_then(|m| m.rsplit('/').next());
            load_texture(uri, normal, device, queue, format).await
        }
    }
}

fn validate_buffers(gltf: &gltf::Gltf, buffers: &[Vec<u8>]) -> Result<()> {
    for buffer in gltf.buffers() {
        ensure!(
            buffers[buffer.index()].len() >= buffer.length(),
            "Truncated glTF buffer"
        );
    }
    for view in gltf.views() {
        ensure!(
            view.offset()
                .checked_add(view.length())
                .is_some_and(|end| end <= buffers[view.buffer().index()].len()),
            "Invalid glTF buffer view"
        );
    }
    for accessor in gltf.accessors() {
        if let Some(view) = accessor.view() {
            let stride = view.stride().unwrap_or(accessor.size());
            let end = accessor
                .count()
                .saturating_sub(1)
                .checked_mul(stride)
                .and_then(|n| n.checked_add(accessor.offset()))
                .and_then(|n| n.checked_add(accessor.size()));
            ensure!(
                accessor.count() > 0
                    && stride >= accessor.size()
                    && end.is_some_and(|n| n <= view.length()),
                "glTF accessor exceeds its buffer view"
            );
        }
    }
    Ok(())
}

pub(super) fn from_files(entry: &str, files: &ModelFiles) -> Result<(gltf::Gltf, Vec<Vec<u8>>)> {
    let mut gltf = gltf::Gltf::from_slice(
        files
            .get(entry)
            .with_context(|| format!("Missing glTF {entry}"))?,
    )?;
    let mut buffers = Vec::new();
    let mut blob = gltf.blob.take();
    for buffer in gltf.buffers() {
        let data = match buffer.source() {
            gltf::buffer::Source::Bin => blob.take().context("Missing GLB buffer")?,
            gltf::buffer::Source::Uri(uri) => bytes(files, entry, uri)?,
        };
        buffers.push(data);
    }
    validate_buffers(&gltf, &buffers)?;
    Ok((gltf, buffers))
}

pub(super) fn image_bytes<'a>(
    source: gltf::Image<'a>,
    entry: &str,
    files: &ModelFiles,
    buffers: &[Vec<u8>],
) -> Result<(Vec<u8>, Option<&'a str>)> {
    Ok(match source.source() {
        gltf::image::Source::Uri { uri, mime_type } => (bytes(files, entry, uri)?, mime_type),
        gltf::image::Source::View { view, mime_type } => (
            buffers[view.buffer().index()][view.offset()..view.offset() + view.length()].to_vec(),
            Some(mime_type),
        ),
    })
}

pub(super) fn cpu_meshes(entry: &str, files: &ModelFiles) -> Result<Vec<CpuMesh>> {
    let (gltf, buffers) = from_files(entry, files)?;
    let image = |source: gltf::Image| -> Result<CpuImage> {
        let (data, _) = image_bytes(source, entry, files, &buffers)?;
        CpuImage::decode(&data)
    };
    let scene = gltf
        .default_scene()
        .or_else(|| gltf.scenes().next())
        .ok_or_else(|| anyhow!("{entry} has no scene"))?;
    let mut meshes = Vec::new();
    let mut stack: Vec<(gltf::Node, Matrix4<f32>)> =
        scene.nodes().map(|n| (n, Matrix4::identity())).collect();
    while let Some((node, parent)) = stack.pop() {
        let transform = parent * Matrix4::from(node.transform().matrix());
        stack.extend(node.children().map(|child| (child, transform)));
        let Some(mesh) = node.mesh() else { continue };
        let normal_matrix = normal_matrix(transform);
        for primitive in mesh.primitives() {
            ensure!(
                primitive.mode() == gltf::mesh::Mode::Triangles,
                "only triangle glTF meshes are supported"
            );
            let reader = primitive.reader(|b| buffers.get(b.index()).map(Vec::as_slice));
            let positions: Vec<[f32; 3]> = reader
                .read_positions()
                .ok_or_else(|| anyhow!("missing vertex positions"))?
                .collect();
            let normals: Vec<[f32; 3]> = reader
                .read_normals()
                .map_or_else(Vec::new, Iterator::collect);
            let uvs: Vec<[f32; 2]> = reader
                .read_tex_coords(0)
                .map_or_else(Vec::new, |t| t.into_f32().collect());
            let indices: Vec<u32> = match reader.read_indices() {
                Some(indices) => indices.into_u32().collect(),
                None => (0..positions.len() as u32).collect(),
            };
            ensure!(
                indices.len().is_multiple_of(3)
                    && indices.iter().all(|&i| (i as usize) < positions.len()),
                "invalid glTF indices"
            );
            let vertices = positions
                .iter()
                .enumerate()
                .map(|(i, &p)| {
                    let position = transform * Vector4::new(p[0], p[1], p[2], 1.0);
                    let normal = normals.get(i).map_or([0.0, 1.0, 0.0], |&n| {
                        let n = normal_matrix * Vector3::from(n);
                        let length = (n.x * n.x + n.y * n.y + n.z * n.z).sqrt().max(1e-12);
                        [n.x / length, n.y / length, n.z / length]
                    });
                    ModelVertex {
                        position: [position.x, position.y, position.z],
                        tex_coords: uvs.get(i).copied().unwrap_or([0.0, 0.0]),
                        normal,
                        tangent: [0.0; 3],
                        bitangent: [0.0; 3],
                    }
                })
                .collect();
            // A mirroring transform turns the triangles inside out; flip them back.
            let mut indices = indices;
            if transform.determinant() < 0.0 {
                indices.chunks_exact_mut(3).for_each(|t| t.swap(1, 2));
            }
            let material = primitive.material();
            let pbr = material.pbr_metallic_roughness();
            meshes.push(CpuMesh {
                material: material.name().unwrap_or("").to_owned(),
                vertices,
                indices,
                base_color: pbr
                    .base_color_texture()
                    .map(|t| image(t.texture().source()))
                    .transpose()?,
                color: pbr.base_color_factor(),
            });
        }
    }
    Ok(meshes)
}

/// The matrix that transforms normals by `transform` (the inverse transpose of its 3 × 3 part).
fn normal_matrix(transform: Matrix4<f32>) -> Matrix3<f32> {
    let m = Matrix3::from_cols(
        transform.x.truncate(),
        transform.y.truncate(),
        transform.z.truncate(),
    );
    m.invert().map_or(m, |inverse| inverse.transpose())
}
