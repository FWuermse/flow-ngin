struct Sun {
    view_proj: mat4x4<f32>,
    direction: vec3<f32>,
    shadow_strength: f32,
    color: vec3<f32>,
    normal_offset: f32,
    ambient: vec3<f32>,
}
@group(2) @binding(0) var<uniform> sun: Sun;
@group(2) @binding(1) var sun_depth: texture_depth_2d;
@group(2) @binding(2) var sun_sampler: sampler_comparison;

// Only direct sunlight is attenuated by the shadow map.
fn sunlight(clip: vec4<f32>) -> vec3<f32> {
    if sun.shadow_strength == 0.0 { return sun.color; }
    let ndc = clip.xyz / clip.w;
    let uv = ndc.xy * vec2<f32>(0.5, -0.5) + 0.5;
    if any(uv < vec2<f32>(0.0)) || any(uv > vec2<f32>(1.0)) || ndc.z < 0.0 || ndc.z > 1.0 {
        return sun.color;
    }
    let visible = textureSampleCompareLevel(sun_depth, sun_sampler, uv, ndc.z);
    return sun.color * mix(1.0, visible, sun.shadow_strength);
}

// Normal and directions are in tangent space. Normalize after interpolation.
fn scene_lighting(clip: vec4<f32>, normal: vec3<f32>, to_sun: vec3<f32>,
                  to_eye: vec3<f32>, shininess: f32) -> vec3<f32> {
    let n = select(vec3<f32>(0.0, 0.0, 1.0), normalize(normal), dot(normal, normal) > 1e-4);
    let light_dir = normalize(to_sun);
    let half_dir = normalize(normalize(to_eye) + light_dir);
    let diffuse = max(dot(n, light_dir), 0.0);
    let specular = pow(max(dot(n, half_dir), 0.0), shininess);
    return sun.ambient + sunlight(clip) * (diffuse + specular);
}
