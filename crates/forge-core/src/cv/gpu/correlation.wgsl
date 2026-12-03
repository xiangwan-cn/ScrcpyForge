// TM_CCOEFF_NORMED, independently centered per channel. Accumulate exact
// integer sums before normalizing; centering reduces cancellation for flat
// windows. Only coarse score maps are offloaded, never final click decisions.
struct Params {
    image_width: u32,
    image_height: u32,
    template_width: u32,
    template_height: u32,
    output_width: u32,
    output_height: u32,
    template_anchor: u32,
    area: u32,
    sum0: i32,
    sum1: i32,
    sum2: i32,
    _pad: u32,
    variance: f32,
    inv_area: f32,
    _pad2: u32,
    _pad3: u32,
};
@group(0) @binding(0) var<storage, read> image: array<u32>;
@group(0) @binding(1) var<storage, read> templ: array<u32>;
@group(0) @binding(2) var<storage, read_write> scores: array<f32>;
@group(0) @binding(3) var<uniform> p: Params;

fn channels(pixel: u32) -> vec3<i32> {
    return vec3<i32>(i32(pixel & 255u), i32((pixel >> 8u) & 255u), i32((pixel >> 16u) & 255u));
}

@compute @workgroup_size(8, 8, 1)
fn correlate(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    if x >= p.output_width || y >= p.output_height { return; }
    let image_anchor = channels(image[y * p.image_width + x]);
    let template_anchor = channels(p.template_anchor);
    var sums = vec3<i32>(0);
    var squares = vec3<i32>(0);
    var products = vec3<i32>(0);
    for (var row = 0u; row < p.template_height; row += 1u) {
        let ip = (y + row) * p.image_width + x;
        let tp = row * p.template_width;
        for (var col = 0u; col < p.template_width; col += 1u) {
            let a = channels(image[ip + col]) - image_anchor;
            let b = channels(templ[tp + col]) - template_anchor;
            sums += a;
            squares += a * a;
            products += a * b;
        }
    }
    let s = vec3<f32>(sums);
    let t = vec3<f32>(f32(p.sum0), f32(p.sum1), f32(p.sum2));
    let variance = f32(squares.x + squares.y + squares.z) - dot(s, s) * p.inv_area;
    let numerator = f32(products.x + products.y + products.z) - dot(s, t) * p.inv_area;
    var score = 0.0;
    if variance > 0.5 {
        score = clamp(numerator / sqrt(variance * p.variance), -1.0, 1.0);
    }
    scores[y * p.output_width + x] = score;
}
