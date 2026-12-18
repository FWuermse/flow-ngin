//! Model loading from caller-owned files, including browser file selections.
use super::{default_material, mesh, model_files::bytes, obj, texture::diffuse_normal_layout};
use crate::{
    data_structures::{
        model::{Material, Model},
        scene_graph::{ContainerNode, SceneNode, to_scene_node},
        texture::Texture,
    },
    pick::PickId,
};
use anyhow::{Result, anyhow, ensure};
use std::collections::HashMap;

pub use super::ModelFiles as AssetFiles;

/// Load an OBJ and its selected MTL/texture dependencies without filesystem access.
pub fn load_model_obj_from_files(
    entry: &str,
    files: &AssetFiles,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> Result<Model> {
    load_obj_files(entry, files, device, queue, true)
}

/// Load only OBJ geometry, ignoring material libraries and texture dependencies.
/// Useful for untextured overlays such as blueprint guides.
pub fn load_obj_geometry_from_files(
    entry: &str,
    files: &AssetFiles,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> Result<Model> {
    load_obj_files(entry, files, device, queue, false)
}

fn load_obj_files(
    entry: &str,
    files: &AssetFiles,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    textured: bool,
) -> Result<Model> {
    let obj::Obj {
        models,
        materials,
        material_base,
    } = obj::from_files(entry, files, textured)?;
    let layout = diffuse_normal_layout(device);
    let mut gpu_materials = Vec::new();
    for mat in materials {
        let base = material_base.get(&mat.name).map_or(entry, String::as_str);
        let diffuse = match mat
            .diffuse_texture
            .as_deref()
            .map(obj::mtl_texture_path)
            .filter(|s| !s.is_empty())
        {
            Some(uri) => {
                Texture::from_bytes(device, queue, &bytes(files, base, uri)?, uri, None, false)?
            }
            None => {
                let [r, g, b] = mat.diffuse.unwrap_or([0.8; 3]);
                Texture::from_linear_color([r, g, b, 1.0], device, queue)
            }
        };
        let normal = match mat
            .normal_texture
            .as_deref()
            .map(obj::mtl_texture_path)
            .filter(|s| !s.is_empty())
        {
            Some(uri) => {
                Texture::from_bytes(device, queue, &bytes(files, base, uri)?, uri, None, true)?
            }
            None => Texture::create_default_normal_map(1, 1, device, queue),
        };
        gpu_materials.push(Material::new(device, &mat.name, diffuse, normal, &layout)?);
    }
    let fallback = gpu_materials.len();
    gpu_materials.push(default_material(device, queue)?);
    let mut meshes = mesh::load_meshes(&models, entry, device)
        .into_iter()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (mesh, source) in meshes.iter_mut().zip(&models) {
        mesh.material = obj::obj_material_index(source.mesh.material_id, fallback);
        ensure!(
            mesh.material < gpu_materials.len(),
            "Invalid OBJ material index"
        );
    }
    ensure!(!meshes.is_empty(), "OBJ contains no meshes");
    Ok(Model {
        meshes,
        materials: gpu_materials,
    })
}

/// Load a static glTF/GLB hierarchy from selected files and embedded resources.
pub fn load_model_gltf_from_files(
    id: impl Into<PickId>,
    entry: &str,
    files: &AssetFiles,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> Result<Box<dyn SceneNode>> {
    load_gltf_files(id.into(), entry, files, device, queue, true)
}

/// Load glTF/GLB geometry and node transforms without image dependencies.
/// External geometry buffers must still be present in `files`.
pub fn load_gltf_geometry_from_files(
    id: impl Into<PickId>,
    entry: &str,
    files: &AssetFiles,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> Result<Box<dyn SceneNode>> {
    load_gltf_files(id.into(), entry, files, device, queue, false)
}

fn load_gltf_files(
    id: PickId,
    entry: &str,
    files: &AssetFiles,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    textured: bool,
) -> Result<Box<dyn SceneNode>> {
    let (gltf, buffers) = super::gltf::from_files(entry, files)?;
    for mesh in gltf.meshes() {
        for p in mesh.primitives() {
            ensure!(
                p.mode() == gltf::mesh::Mode::Triangles,
                "Only triangle glTF meshes are supported"
            );
            let reader = p.reader(|b| Some(buffers[b.index()].as_slice()));
            let n = reader
                .read_positions()
                .ok_or_else(|| anyhow!("Missing vertex positions"))?
                .count();
            ensure!(n > 0, "Empty glTF primitive");
            if let Some(indices) = reader.read_indices() {
                let indices: Vec<_> = indices.into_u32().collect();
                ensure!(
                    indices.len() % 3 == 0 && indices.iter().all(|&i| (i as usize) < n),
                    "Invalid glTF indices"
                );
            } else {
                ensure!(n % 3 == 0, "Invalid triangle vertex count");
            }
            for (_, accessor) in p.attributes() {
                ensure!(accessor.count() == n, "Mismatched glTF attributes");
            }
        }
    }
    let image = |source: gltf::Image, normal| -> Result<Texture> {
        let (data, format) = super::gltf::image_bytes(source, entry, files, &buffers)?;
        Texture::from_bytes(
            device,
            queue,
            &data,
            entry,
            format.and_then(|m| m.rsplit('/').next()),
            normal,
        )
    };
    let layout = diffuse_normal_layout(device);
    let mut materials = Vec::new();
    for mat in gltf.materials() {
        if !textured {
            materials.push(default_material(device, queue)?);
            continue;
        }
        let pbr = mat.pbr_metallic_roughness();
        let diffuse = match pbr.base_color_texture() {
            Some(t) => image(t.texture().source(), false)?,
            None => Texture::from_linear_color(pbr.base_color_factor(), device, queue),
        };
        let normal = match mat.normal_texture() {
            Some(t) => image(t.texture().source(), true)?,
            None => Texture::create_default_normal_map(1, 1, device, queue),
        };
        materials.push(Material::new(
            device,
            mat.name().unwrap_or("Material"),
            diffuse,
            normal,
            &layout,
        )?);
    }
    materials.push(default_material(device, queue)?);
    let scene = gltf
        .default_scene()
        .or_else(|| gltf.scenes().next())
        .ok_or_else(|| anyhow!("glTF contains no scene"))?;
    let mut root = ContainerNode::new(1, Vec::new());
    for node in scene.nodes() {
        root.add_child(to_scene_node(
            id,
            node,
            &buffers,
            device,
            &materials,
            &HashMap::new(),
        ));
    }
    root.update_world_transform_all();
    ensure!(
        !root.get_renders().is_empty(),
        "glTF scene contains no meshes"
    );
    Ok(Box::new(root))
}
