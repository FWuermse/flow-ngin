use std::io::{BufReader, Cursor};

use crate::data_structures::{model, texture};

pub fn diffuse_normal_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
        label: Some("Model texture_bind_group_layout"),
    })
}

#[cfg(target_arch = "wasm32")]
pub fn format_url(file_name: &str) -> reqwest::Url {
    try_format_url(file_name).expect("Invalid asset URL")
}

#[cfg(target_arch = "wasm32")]
fn try_format_url(file_name: &str) -> anyhow::Result<reqwest::Url> {
    let window = web_sys::window().ok_or_else(|| anyhow::anyhow!("No browser window"))?;
    let origin = window
        .location()
        .origin()
        .map_err(|error| anyhow::anyhow!("Cannot read origin: {error:?}"))?;
    let base = reqwest::Url::parse(&format!("{origin}/assets/"))?;
    Ok(base.join(file_name)?)
}

pub async fn load_string(file_name: &str) -> anyhow::Result<String> {
    #[cfg(target_arch = "wasm32")]
    let txt = {
        let url = try_format_url(file_name)?;
        reqwest::get(url).await?.error_for_status()?.text().await?
    };
    #[cfg(not(target_arch = "wasm32"))]
    let txt = {
        // TODO: pass env for absolute path from lib caller
        let path = std::path::Path::new("./").join("assets").join(file_name);
        tokio::fs::read_to_string(path).await?
    };

    Ok(txt)
}

pub async fn load_binary(file_name: &str) -> anyhow::Result<Vec<u8>> {
    #[cfg(target_arch = "wasm32")]
    let data = {
        let url = try_format_url(file_name)?;
        reqwest::get(url)
            .await?
            .error_for_status()?
            .bytes()
            .await?
            .to_vec()
    };
    #[cfg(not(target_arch = "wasm32"))]
    // TODO make async
    let data = {
        // TODO: pass env for absolute path from lib caller
        let path = std::path::Path::new("./").join("assets").join(file_name);
        tokio::fs::read(path).await?
    };

    Ok(data)
}

pub async fn load_texture(
    file_name: &str,
    is_normal_map: bool,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: Option<&str>,
) -> anyhow::Result<texture::Texture> {
    let (file_name, device, queue) = (file_name.to_owned(), device.clone(), queue.clone());
    let format = format.map(str::to_owned);
    super::background_load(async move {
        let data = load_binary(&file_name).await?;
        texture::Texture::from_bytes(
            &device,
            &queue,
            &data,
            &file_name,
            format.as_deref(),
            is_normal_map,
        )
    })
    .await
}

pub async fn load_textures(
    file_name: &str,
    queue: &wgpu::Queue,
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
) -> anyhow::Result<(Vec<model::Material>, Vec<tobj::Model>)> {
    let obj_text: String = load_string(file_name).await?;
    // TODO: also make async if not wasm
    let obj_cursor = Cursor::new(obj_text);
    let mut obj_reader = BufReader::new(obj_cursor);

    let (models, obj_materials) = tobj::load_obj_buf_async(
        &mut obj_reader,
        &tobj::LoadOptions {
            triangulate: true,
            single_index: true,
            ..Default::default()
        },
        |p| async move {
            let mat_text = load_string(&p).await.map_err(|error| {
                log::error!("Failed to load material {p}: {error:#}");
                tobj::LoadError::OpenFileFailed
            })?;
            tobj::load_mtl_buf(&mut BufReader::new(Cursor::new(mat_text)))
        },
    )
    .await?;

    // We rather use a default normal map when none is passed instead of changing the pipeline
    let mut materials = Vec::new();
    for m in obj_materials? {
        let diffuse_texture = match m
            .diffuse_texture
            .as_deref()
            .map(super::mtl_texture_path)
            .filter(|s| !s.is_empty())
        {
            Some(m_diffuse_texture) => {
                load_texture(m_diffuse_texture, false, device, queue, None).await?
            }
            None => {
                let [r, g, b] = m.diffuse.unwrap_or([0.8; 3]);
                texture::Texture::from_linear_color([r, g, b, 1.0], device, queue)
            }
        };
        let normal_texture = match m
            .normal_texture
            .as_deref()
            .map(super::mtl_texture_path)
            .filter(|s| !s.is_empty())
        {
            Some(m_normal_texture) => {
                load_texture(m_normal_texture, true, device, queue, None).await?
            }
            None => texture::Texture::create_default_normal_map(1, 1, device, queue),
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
                super::default_material(device, queue)?
            }
        };
        materials.push(material);
    }
    Ok((materials, models))
}
