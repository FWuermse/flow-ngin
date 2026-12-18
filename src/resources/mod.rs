use crate::{
    data_structures::{model, scene_graph::SceneNode, texture::Texture},
    pick::PickId,
};
use texture::{diffuse_normal_layout, load_binary};

pub mod animation;
#[cfg(feature = "asset-bundles")]
mod asset_bundle;
mod gltf;
pub mod mesh;
mod model_files;
mod obj;
pub mod pick;
pub mod texture;

#[cfg(feature = "asset-bundles")]
pub use asset_bundle::{
    AssetFiles, load_gltf_geometry_from_files, load_model_gltf_from_files,
    load_model_obj_from_files, load_obj_geometry_from_files,
};
pub use gltf::load_model_gltf;
pub use model_files::{
    CpuImage, CpuMesh, ModelFiles, cpu_meshes_from_files, load_cpu_image, load_cpu_meshes,
    load_model_files,
};
pub use obj::load_model_obj;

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
