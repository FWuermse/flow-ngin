struct Params { to_previous: mat4x4<f32>, inverse: mat4x4<f32>, detail: vec4<f32>, coverage: f32 }
@group(0) @binding(0) var current: texture_2d<f32>;
// An unfiltered float load also works on GL where depth textureLoad is unavailable.
@group(0) @binding(1) var depth: texture_2d<f32>;
@group(0) @binding(2) var history: texture_2d<f32>;
@group(0) @binding(3) var linear_sampler: sampler;
@group(0) @binding(4) var<uniform> params: Params;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
}

struct Result { @location(0) scene: vec4<f32>, @location(1) next: vec4<f32> }

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> Result {
    let size = textureDimensions(current);
    let uv = pos.xy / vec2<f32>(size);
    let pixel = vec2<i32>(pos.xy);
    let color = textureLoad(current, pixel, 0);
    let clip = vec4<f32>(uv * vec2<f32>(2.,-2.) + vec2<f32>(-1.,1.), textureLoad(depth,pixel,0).r, 1.);
    let w = 1. / max((params.inverse * clip).w, 0.000016);
    let weighted = params.coverage > 0.;
    let strength = select(1., 1. - color.a, weighted);
    let alpha = select(color.a, 1., weighted);
    let prev = params.to_previous * clip;
    // History contains resolved pixel centres. Remove the sampling offset before reading it.
    let old_uv = prev.xy / max(prev.w, 0.00001) * vec2<f32>(0.5,-0.5) + 0.5 - params.detail.xy / vec2<f32>(size);
    var rgb = color.rgb;
    var mask = 0.;
    var sharpen = vec3<f32>(0.);
    if strength > 0. && prev.w > 0. && all(old_uv >= vec2<f32>(0.)) && all(old_uv < vec2<f32>(1.)) {
        let old = textureSampleLevel(history, linear_sampler, old_uv, 0.);
        let expected = prev.w * w;
        let error = abs(old.a - expected) / max(expected, 0.001);
        let motion = length((old_uv-uv)*vec2<f32>(size));
        // Silhouette samples can alternate between the foreground and background at rest.
        let rejection = smoothstep(0.015,0.09,error) * smoothstep(0.15,2.,motion);
        var sum = vec3<f32>(0.);
        var covered_sum = vec3<f32>(0.);
        var covered_weight = 0.;
        var lo = rgb;
        var hi = rgb;
        for (var y = -1; y <= 1; y++) {
            for (var x = -1; x <= 1; x++) {
                let p = clamp(pixel + vec2<i32>(x,y), vec2<i32>(0), vec2<i32>(size)-1);
                let sample_color = textureLoad(current,p,0);
                let tap = sample_color.rgb;
                // Reconstruct stable stippled coverage without bleeding in opaque foreground.
                if weighted && sample_color.a < 1. {
                    let k = f32((2 - abs(x)) * (2 - abs(y)));
                    covered_sum += tap * k;
                    covered_weight += k;
                }
                sum += tap;
                lo = min(lo,tap);
                hi = max(hi,tap);
            }
        }
        let mean = sum / 9.;
        let prior = clamp(old.rgb,lo,hi);
        let luma = vec3<f32>(0.2126,0.7152,0.0722);
        let contrast = dot(hi-lo,luma);
        let change = dot(abs(prior-color.rgb),luma) / (0.025 + contrast);
        // Avoid accentuating stipple and single-pixel edges.
        mask = smoothstep(0.01,0.15,contrast) * smoothstep(0.2,3.,motion) * (1.-smoothstep(0.18,0.65,change));
        let recovery = mask * params.detail.z;
        let trust = 1. - rejection * mix(0.60,1.,smoothstep(0.1,0.65,change));
        let weight = mix(0.91,0.64,smoothstep(0.,14.,motion)) * trust;
        // Resolve subpixel edges spatially where disocclusion removed history.
        var fresh = mix(rgb,mean,0.28 * rejection * smoothstep(0.03,0.20,contrast));
        if weighted && strength < 1. {
            fresh = covered_sum / max(covered_weight, 1.);
        }
        rgb = mix(fresh,prior,weight * (1.-0.28*recovery));
        sharpen = clamp(rgb + (rgb-mean)*recovery,lo,hi)-rgb;
    }
    // Sharpen the display only. Feeding it back would amplify noise each frame.
    let filtered = select(rgb+sharpen, mix(color.rgb, rgb+sharpen, strength), weighted);
    let overlay_value = select(mask, strength, weighted);
    let display = select(filtered, vec3<f32>(overlay_value), params.detail.w > 0.);
    return Result(vec4<f32>(display,alpha),vec4<f32>(rgb,w));
}
