@group(0) @binding(0) var<uniform> sun_view_proj: mat4x4<f32>;
@group(1) @binding(0) var diffuse: texture_2d<f32>;
@group(1) @binding(1) var filtering: sampler;

struct Vertex {
    @location(0) position: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(3) tangent: vec3<f32>,
    @location(4) bitangent: vec3<f32>,
    @location(5) a: vec4<f32>,
    @location(6) b: vec4<f32>,
    @location(7) c: vec4<f32>,
    @location(8) d: vec4<f32>,
}
struct Surface {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
}
fn project(v: Vertex) -> Surface {
    let model = mat4x4<f32>(v.a, v.b, v.c, v.d);
    return Surface(sun_view_proj * (model * vec4<f32>(v.position, 1.0)), v.uv);
}
@vertex fn vs_main(v: Vertex) -> Surface { return project(v); }
@vertex fn vs_tiled(v: Vertex) -> Surface {
    var out = project(v);
    let m = mat3x3<f32>(v.a.xyz, v.b.xyz, v.c.xyz);
    out.uv *= vec2<f32>(length(m * normalize(v.tangent)), length(m * normalize(v.bitangent)));
    return out;
}
@fragment fn fs_cutout(surface: Surface) {
    if textureSample(diffuse, filtering, surface.uv).a < 0.5 { discard; }
}
