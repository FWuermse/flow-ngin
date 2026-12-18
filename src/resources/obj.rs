use std::{
    collections::HashMap,
    io::{BufReader, Cursor},
};

use anyhow::{Context, Result, ensure};

use super::{
    CpuImage, CpuMesh, ModelFiles, background_load, default_material, mesh,
    model_files::{bytes, resolve},
    texture::{diffuse_normal_layout, load_string, load_texture},
};
use crate::data_structures::{model, texture::Texture};

pub async fn load_model_obj(
    file_name: &str,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> anyhow::Result<model::Model> {
    let (file_name, device, queue) = (file_name.to_owned(), device.clone(), queue.clone());
    background_load(async move { load_model_obj_inner(&file_name, &device, &queue).await }).await
}

async fn load_model_obj_inner(
    file_name: &str,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> anyhow::Result<model::Model> {
    let bind_group_layout = diffuse_normal_layout(device);

    let (mut materials, models) =
        load_textures(file_name, queue, device, &bind_group_layout).await?;
    let fallback = materials.len();
    materials.push(default_material(device, queue)?);
    let mut meshes = Vec::new();
    for (index, result) in mesh::load_meshes(&models, file_name, device)
        .into_iter()
        .enumerate()
    {
        match result {
            Ok(mut mesh) => {
                mesh.material = obj_material_index(models[index].mesh.material_id, fallback);
                meshes.push(mesh);
            }
            Err(error) => log::warn!("Skipping mesh {index} in {file_name}: {error}"),
        }
    }
    Ok(model::Model { meshes, materials })
}

pub async fn load_textures(
    file_name: &str,
    queue: &wgpu::Queue,
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
) -> anyhow::Result<(Vec<model::Material>, Vec<tobj::Model>)> {
    let obj_text: String = load_string(file_name).await?;
    let obj_cursor = Cursor::new(obj_text);
    let mut obj_reader = BufReader::new(obj_cursor);

    let (models, obj_materials) =
        tobj::load_obj_buf_async(&mut obj_reader, &options(), |p| async move {
            let mat_text = load_string(&p).await.map_err(|error| {
                log::error!("Failed to load material {p}: {error:#}");
                tobj::LoadError::OpenFileFailed
            })?;
            tobj::load_mtl_buf(&mut BufReader::new(Cursor::new(mat_text)))
        })
        .await?;

    let mut materials = Vec::new();
    for m in obj_materials? {
        let diffuse_texture = match m
            .diffuse_texture
            .as_deref()
            .map(mtl_texture_path)
            .filter(|s| !s.is_empty())
        {
            Some(m_diffuse_texture) => {
                load_texture(m_diffuse_texture, false, device, queue, None).await?
            }
            None => {
                let [r, g, b] = m.diffuse.unwrap_or([0.8; 3]);
                Texture::from_linear_color([r, g, b, 1.0], device, queue)
            }
        };
        let normal_texture = match m
            .normal_texture
            .as_deref()
            .map(mtl_texture_path)
            .filter(|s| !s.is_empty())
        {
            Some(m_normal_texture) => {
                load_texture(m_normal_texture, true, device, queue, None).await?
            }
            None => Texture::create_default_normal_map(1, 1, device, queue),
        };
        let material = match model::Material::new(
            device,
            &m.name,
            diffuse_texture,
            normal_texture,
            layout,
        ) {
            Ok(material) => material,
            Err(error) => {
                log::warn!(
                    "Failed to create material for mtl ({}) in obj ({file_name}), using default: {error:#}",
                    m.name
                );
                default_material(device, queue)?
            }
        };
        materials.push(material);
    }
    Ok((materials, models))
}

/// Blender can omit `usemtl` for single-material meshes. The fallback follows the MTL materials.
pub(super) fn obj_material_index(material_id: Option<usize>, material_count: usize) -> usize {
    match material_id {
        Some(id) if id < material_count => id,
        None if material_count > 0 => 0,
        _ => material_count,
    }
}

/// File path of an MTL texture statement's value, without its options.
pub(super) fn mtl_texture_path(spec: &str) -> &str {
    let mut rest = spec.trim();
    loop {
        let (option, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let (args, variadic) = match option {
            "-blendu" | "-blendv" | "-boost" | "-bm" | "-cc" | "-clamp" | "-imfchan"
            | "-texres" | "-type" => (1, false),
            "-mm" => (2, true),
            "-o" | "-s" | "-t" => (3, true),
            _ => return rest,
        };
        rest = after.trim_start();
        for _ in 0..args {
            let (arg, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            if arg.is_empty() || (variadic && arg.parse::<f32>().is_err()) {
                break;
            }
            rest = after.trim_start();
        }
    }
}

fn options() -> tobj::LoadOptions {
    tobj::LoadOptions {
        triangulate: true,
        single_index: true,
        ..Default::default()
    }
}

pub(super) struct Obj {
    pub models: Vec<tobj::Model>,
    pub materials: Vec<tobj::Material>,
    // Texture paths are relative to the MTL file that defines the material.
    pub material_base: HashMap<String, String>,
}

pub(super) fn from_files(entry: &str, files: &ModelFiles, textured: bool) -> Result<Obj> {
    let data = files
        .get(entry)
        .with_context(|| format!("Missing OBJ {entry}"))?;
    let material_base = std::cell::RefCell::new(HashMap::new());
    let (models, materials) =
        tobj::load_obj_buf(&mut BufReader::new(Cursor::new(data)), &options(), |path| {
            if !textured {
                return Ok(Default::default());
            }
            let name = path.to_string_lossy();
            let resolved = resolve(entry, &name).map_err(|_| tobj::LoadError::OpenFileFailed)?;
            let data = bytes(files, entry, &name).map_err(|_| tobj::LoadError::OpenFileFailed)?;
            let result = tobj::load_mtl_buf(&mut BufReader::new(Cursor::new(data)))?;
            for mat in &result.0 {
                material_base
                    .borrow_mut()
                    .insert(mat.name.clone(), resolved.clone());
            }
            Ok(result)
        })?;
    Ok(Obj {
        models,
        materials: materials?,
        material_base: material_base.into_inner(),
    })
}

pub(super) fn vertices(mesh: &tobj::Mesh, default_normal: [f32; 3]) -> Vec<model::ModelVertex> {
    mesh.positions
        .chunks_exact(3)
        .enumerate()
        .map(|(i, p)| model::ModelVertex {
            position: [p[0], p[1], p[2]],
            tex_coords: [
                mesh.texcoords.get(2 * i).copied().unwrap_or(0.0),
                1.0 - mesh.texcoords.get(2 * i + 1).copied().unwrap_or(0.0),
            ],
            normal: mesh
                .normals
                .get(3 * i..3 * i + 3)
                .map_or(default_normal, |n| [n[0], n[1], n[2]]),
            tangent: [0.0; 3],
            bitangent: [0.0; 3],
        })
        .collect()
}

pub(super) fn cpu_meshes(entry: &str, files: &ModelFiles) -> Result<Vec<CpuMesh>> {
    let Obj {
        models,
        materials,
        material_base,
    } = from_files(entry, files, true)?;
    let mut meshes = Vec::new();
    for model in models {
        let mesh = &model.mesh;
        let n = mesh.positions.len() / 3;
        ensure!(
            mesh.indices.iter().all(|&i| (i as usize) < n),
            "invalid OBJ indices"
        );
        let vertices = vertices(mesh, [0.0, 1.0, 0.0]);
        let material = obj_material_index(mesh.material_id, materials.len());
        let (name, base_color, color) = match materials.get(material) {
            Some(m) => {
                let base = material_base.get(&m.name).map_or(entry, String::as_str);
                let texture = m
                    .diffuse_texture
                    .as_deref()
                    .map(mtl_texture_path)
                    .filter(|t| !t.is_empty())
                    .map(|t| bytes(files, base, t).and_then(|data| CpuImage::decode(&data)))
                    .transpose()?;
                let [r, g, b] = m.diffuse.unwrap_or([0.8; 3]);
                (m.name.clone(), texture, [r, g, b, 1.0])
            }
            None => (String::new(), None, [0.8, 0.8, 0.8, 1.0]),
        };
        meshes.push(CpuMesh {
            material: name,
            vertices,
            indices: model.mesh.indices,
            base_color,
            color,
        });
    }
    Ok(meshes)
}
