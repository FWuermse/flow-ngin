use std::{
    collections::HashMap,
    convert::identity,
    io::{BufReader, Cursor},
};

use crate::{
    data_structures::{
        model::{self},
        scene_graph::{AnimationClip, ContainerNode, SceneNode, to_scene_node},
        texture::Texture,
    },
    pick::PickId,
    resources::{
        animation::Keyframes,
        texture::{diffuse_normal_layout, load_binary, load_texture},
    },
};

/**
 * This module contains all logic for loading mesh/textures/etc. from external files.
 */
pub mod animation;
#[cfg(feature = "asset-bundles")]
mod asset_bundle;
#[cfg(feature = "asset-bundles")]
pub mod cpu_mesh;
pub mod mesh;
pub mod pick;
pub mod texture;
#[cfg(feature = "asset-bundles")]
pub use asset_bundle::{
    AssetFiles, load_gltf_geometry_from_files, load_model_gltf_from_files,
    load_model_obj_from_files, load_obj_geometry_from_files,
};

#[cfg(not(target_arch = "wasm32"))]
async fn background_load<T: Send + 'static>(
    task: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    match tokio::spawn(task).await {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_arch = "wasm32")]
async fn background_load<T>(task: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    task.await
}

/// A loaded asset.
pub struct Asset {
    pub path: String,
    pub pick_id: PickId,
    pub source: AssetSource,
}

/// Owned asset contents.
pub enum AssetSource {
    Model(model::Model),
    Scene(Box<dyn SceneNode>),
    Bytes(Vec<u8>),
    /// A decoded sound (wav, ogg, mp3, flac), playable with `ctx.audio.play_sound`.
    #[cfg(feature = "audio")]
    Sound(crate::audio::Sound),
}

/// A failed asset request.
#[derive(Debug)]
pub struct LoadErr {
    pub path: String,
    pub pick_id: PickId,
    pub source: anyhow::Error,
}

impl std::fmt::Display for LoadErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Failed to load {}: {:#}", self.path, self.source)
    }
}

fn asset_extension(path: &str) -> String {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let authority = path
        .split_once("://")
        .map(|(_, rest)| rest)
        .or_else(|| path.strip_prefix("//"));
    let path = match authority {
        Some(rest) => rest.find('/').map(|start| &rest[start..]).unwrap_or(""),
        None => path,
    };
    std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub(crate) async fn load_assets(
    paths: Vec<(String, PickId)>,
    gpu: crate::context::InitContext,
) -> Result<Vec<Asset>, Vec<LoadErr>> {
    let results = futures::future::join_all(
        paths
            .into_iter()
            .map(|(path, pick_id)| load_asset(path, pick_id, gpu.clone())),
    )
    .await;
    let mut assets = Vec::new();
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok(asset) => assets.push(asset),
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        Ok(assets)
    } else {
        Err(errors)
    }
}

pub(crate) async fn load_asset(
    path: String,
    pick_id: PickId,
    gpu: crate::context::InitContext,
) -> Result<Asset, LoadErr> {
    let result = match asset_extension(&path).as_str() {
        "obj" => load_model_obj(&path, &gpu.device, &gpu.queue)
            .await
            .map(AssetSource::Model),
        "gltf" | "glb" => load_model_gltf(pick_id, &path, &gpu.device, &gpu.queue)
            .await
            .map(|scene| AssetSource::Scene(scene)),
        #[cfg(feature = "audio")]
        "wav" | "ogg" | "mp3" | "flac" => match load_binary(&path).await {
            Ok(bytes) => gpu.audio.decode(bytes).await.map(AssetSource::Sound),
            Err(err) => Err(err),
        },
        _ => load_binary(&path).await.map(AssetSource::Bytes),
    };
    match result {
        Ok(source) => Ok(Asset {
            path,
            pick_id,
            source,
        }),
        Err(source) => Err(LoadErr {
            path,
            pick_id,
            source,
        }),
    }
}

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
        texture::load_textures(file_name, queue, device, &bind_group_layout).await?;
    let fallback = materials.len();
    materials.push(default_material(device, queue)?);
    let meshes = mesh::load_meshes(&models, file_name, device);
    let meshes = meshes.into_iter().zip(&models).enumerate().filter_map(|(idx, (result, source))| {
        match result {
            Ok(mut mesh) => {
                mesh.material = obj_material_index(source.mesh.material_id, fallback);
                Some(mesh)
            }
            Err(_) => {
                log::warn!("Mesh at index {} in file {} could not be loaded due to overflows. Make sure you use the right scale in your .obj export settings.", idx, file_name);
                None
            },
        }
    }).collect();

    let model = model::Model { meshes, materials };
    Ok(model)
}

/// Loads a gltf model incl. aninmations into a `SceneNode`.
///
/// `id` is a unique identifyer to identify click events on this resource.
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
    let gltf_text = load_binary(file_name).await?;
    let gltf_cursor = Cursor::new(gltf_text);
    let gltf_reader = BufReader::new(gltf_cursor);
    let gltf = gltf::Gltf::from_reader(gltf_reader)?;

    // Load buffers
    let mut buffer_data = Vec::new();
    for buffer in gltf.buffers() {
        match buffer.source() {
            gltf::buffer::Source::Bin => {
                if let Some(blob) = gltf.blob.as_deref() {
                    buffer_data.push(blob.into());
                };
            }
            gltf::buffer::Source::Uri(uri) => {
                let bin = load_binary(uri).await?;
                buffer_data.push(bin);
            }
        }
    }
    // Load animations
    let mut animations: HashMap<usize, Vec<AnimationClip>> = HashMap::new();
    for animation in gltf.animations() {
        for channel in animation.channels() {
            let reader = channel.reader(|buffer| Some(&buffer_data[buffer.index()]));
            let timestamps = if let Some(inputs) = reader.read_inputs() {
                match inputs {
                    gltf::accessor::Iter::Standard(times) => {
                        let times: Vec<f32> = times.collect();
                        times
                    }
                    gltf::accessor::Iter::Sparse(_) => {
                        let times: Vec<f32> = Vec::new();
                        times
                    }
                }
            } else {
                log::warn!("No animation found in channel {}", channel.index());
                let times: Vec<f32> = Vec::new();
                times
            };
            let keyframes = if let Some(outputs) = reader.read_outputs() {
                match outputs {
                    gltf::animation::util::ReadOutputs::Translations(translation) => {
                        let translation_vec = translation
                            .map(|tr| {
                                let vector = tr.into();
                                vector
                            })
                            .collect();
                        Keyframes::Translation(translation_vec)
                    }
                    gltf::animation::util::ReadOutputs::Rotations(rotation) => {
                        let quaternions: Vec<cgmath::Quaternion<f32>> = rotation
                            .into_f32()
                            .map(|quat| {
                                let quat = quat.into();
                                quat
                            })
                            .collect();
                        Keyframes::Rotation(quaternions)
                    }
                    gltf::animation::util::ReadOutputs::Scales(scales) => {
                        let quaternion = scales
                            .map(|sc| {
                                let sc = sc.into();
                                sc
                            })
                            .collect();
                        Keyframes::Scale(quaternion)
                    }
                    // TODO: implement morphing
                    gltf::animation::util::ReadOutputs::MorphTargetWeights(_) => Keyframes::Other,
                }
            } else {
                log::warn!("No Keyframes found in channel {}", channel.index());
                Keyframes::Other
            };
            let name = animation.name().unwrap_or("Default").to_string();
            let animation = AnimationClip {
                name,
                keyframes,
                timestamps,
            };
            animations
                .entry(channel.target().node().index())
                .and_modify(|v| v.push(animation.clone()))
                .or_insert(vec![animation]);
        }
    }
    // Load materials
    let mut materials = Vec::new();
    for material in gltf.materials() {
        let pbr = material.pbr_metallic_roughness();
        let texture_source = &pbr
            .base_color_texture()
            .map(|tex| tex.texture().source().source());
        let diffuse_texture = match texture_source {
            Some(gltf::image::Source::View { view, mime_type }) => {
                let diffuse_texture = Texture::from_bytes(
                    device,
                    queue,
                    &buffer_data[view.buffer().index()]
                        [view.offset()..view.offset() + view.length()],
                    file_name,
                    mime_type.split('/').last(),
                    false,
                )?;
                diffuse_texture
            }
            Some(gltf::image::Source::Uri { uri, mime_type }) => {
                let diffuse_texture = load_texture(
                    uri,
                    false,
                    device,
                    queue,
                    mime_type.map(|mt| mt.split('/').last().map_or("jpg", identity)),
                )
                .await?;
                diffuse_texture
            }
            None => Texture::from_linear_color(pbr.base_color_factor(), device, queue),
        };
        let normal_texture = if let Some(texture) = material.normal_texture() {
            // TODO: add this as param for Textures
            // let sampler = texture.texture().sampler().mag_filter().unwrap();
            // println!("tex: {:?}", sampler);
            // let sampler = texture.texture().sampler().min_filter().unwrap();
            // println!("tex: {:?}", sampler);
            // let sampler = texture.texture().sampler().wrap_s();
            // println!("tex: {:?}", sampler);
            // let sampler = texture.texture().sampler().wrap_t();
            // println!("tex: {:?}", sampler);
            // let sampler = texture.texture().sampler().index().unwrap();
            // println!("tex: {:?}", sampler);
            match &texture.texture().source().source() {
                gltf::image::Source::View { view, mime_type: _ } => {
                    let texture = Texture::from_bytes(
                        device,
                        queue,
                        &buffer_data[view.buffer().index()]
                            [view.offset()..view.offset() + view.length()],
                        file_name,
                        None,
                        true,
                    )?;
                    texture
                }
                // TODO: parse and pass the mime_type so that the img lib does't have to guess
                gltf::image::Source::Uri { uri, mime_type: _ } => {
                    let texture = load_texture(uri, true, device, queue, None).await?;
                    texture
                }
            }
        } else {
            Texture::create_default_normal_map(2, 2, device, queue)
        };
        let name = format!("{}.gltf", file_name);
        let name = name.as_str();
        let layout = &diffuse_normal_layout(device);
        if let Ok(material) =
            model::Material::new(device, name, diffuse_texture, normal_texture, layout)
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

/// Material index for an OBJ mesh given `material_count` MTL materials, followed by the default at
/// index `material_count`. Blender omits `usemtl` for single-material meshes, so a mesh without one
/// uses the first MTL material when there is one.
pub(crate) fn obj_material_index(material_id: Option<usize>, material_count: usize) -> usize {
    match material_id {
        Some(id) if id < material_count => id,
        None if material_count > 0 => 0,
        _ => material_count,
    }
}

/// File path of an MTL texture statement's value, without its options.
pub(crate) fn mtl_texture_path(spec: &str) -> &str {
    let mut rest = spec.trim();
    loop {
        let (option, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        // Options and how many arguments they take; the variadic ones take up to that many numbers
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

fn default_material(device: &wgpu::Device, queue: &wgpu::Queue) -> anyhow::Result<model::Material> {
    diffuse_material(
        device,
        queue,
        "Default",
        Texture::from_color([210, 210, 210, 255], device, queue),
    )
}

fn diffuse_material(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    name: &str,
    diffuse: Texture,
) -> anyhow::Result<model::Material> {
    model::Material::new(
        device,
        name,
        diffuse,
        Texture::create_default_normal_map(1, 1, device, queue),
        &diffuse_normal_layout(device),
    )
}

/// Puts `texture` onto a quad of the given `height` (width from the texture's aspect ratio),
/// bottom-centred at the origin and facing +Z.
pub(crate) fn sprite_model(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: Texture,
    height: f32,
) -> anyhow::Result<model::Model> {
    let w = height * texture.texture.width() as f32 / texture.texture.height() as f32 / 2.0;
    let quad = tobj::Mesh {
        positions: vec![-w, 0.0, 0.0, w, 0.0, 0.0, w, height, 0.0, -w, height, 0.0],
        texcoords: vec![0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0],
        normals: [0.0, 0.0, 1.0].repeat(4),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..Default::default()
    };
    let meshes = mesh::load_meshes(
        &vec![tobj::Model::new(quad, "sprite".into())],
        "sprite",
        device,
    )
    .into_iter()
    .collect::<Result<_, _>>()?;
    let materials = vec![diffuse_material(device, queue, "sprite", texture)?];
    Ok(model::Model { meshes, materials })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod load_tests;
