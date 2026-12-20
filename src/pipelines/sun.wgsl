// A zero direction selects the original point light. Only direct light is shadowed.
struct Sun {
    view_proj: mat4x4<f32>,
    direction_strength: vec4<f32>,
    color_offset: vec4<f32>,
}
@group(2) @binding(1) var<uniform> sun: Sun;
@group(2) @binding(2) var sun_depth: texture_depth_2d;
@group(2) @binding(3) var sun_sampler: sampler_comparison;

fn directional() -> bool {
    return any(sun.direction_strength.xyz != vec3<f32>(0.0));
}

fn sunlight(clip: vec4<f32>, point_color: vec3<f32>) -> vec3<f32> {
    if !directional() { return point_color; }
    let ndc = clip.xyz / clip.w;
    let uv = ndc.xy * vec2<f32>(0.5,-0.5) + 0.5;
    let color = sun.color_offset.rgb;
    if any(uv < vec2<f32>(0.0)) || any(uv > vec2<f32>(1.0)) || ndc.z < 0.0 || ndc.z > 1.0 {
        return color;
    }
    let visible = textureSampleCompareLevel(sun_depth, sun_sampler, uv, ndc.z);
    return color * mix(1.0, visible, sun.direction_strength.w);
}
