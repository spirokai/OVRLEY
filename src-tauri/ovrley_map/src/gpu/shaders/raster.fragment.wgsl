struct Output {
    @location(0) out_color: vec4<f32>,
};

@group(0) @binding(0) var raster: texture_2d<f32>;
@group(0) @binding(1) var raster_sampler: sampler;

// The texture is premultiplied, and so is the blend.
@fragment
fn main(@location(0) v_texel: vec2<f32>) -> Output {
    return Output(textureSample(raster, raster_sampler, v_texel));
}
