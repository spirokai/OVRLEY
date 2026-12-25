struct VertexOutput {
    @location(0) v_texel: vec2<f32>,
    @builtin(position) position: vec4<f32>,
};

const EXTENT: f32 = 4096.0;

// One satellite tile's square, drawn where its mask is, as `tile_mask.vertex.wgsl` draws it.
@vertex
fn main(
    @location(4) translate1: vec4<f32>,
    @location(5) translate2: vec4<f32>,
    @location(6) translate3: vec4<f32>,
    @location(7) translate4: vec4<f32>,
    @builtin(vertex_index) vertex_idx: u32,
) -> VertexOutput {
    var CORNERS: array<vec2<f32>, 6> = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
    );
    let corner = CORNERS[vertex_idx];

    var final_position = mat4x4<f32>(translate1, translate2, translate3, translate4) * vec4<f32>(corner * EXTENT, 0.0, 1.0);
    final_position.z = 1.0;
    return VertexOutput(corner, final_position);
}
