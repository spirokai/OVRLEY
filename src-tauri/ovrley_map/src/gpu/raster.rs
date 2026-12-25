//! Satellite tiles: JPEG or PNG images drawn as textured tile squares, with no geometry or labels.
//!
//! Both hosts decode with [`decode_raster_tile`], export on its tile threads and the preview in its
//! decode workers, so the two draw the same texels. A decoded tile is premultiplied RGBA8, so filtering
//! keeps transparent texels' colour out of their neighbours, and it blends over the style's opaque
//! background as premultiplied alpha.
//!
//! Each resident tile has its own texture, sampled through one shared sampler. Residency is bounded by
//! [`raster_tile_capacity`]: loading a tile past it evicts the oldest tile outside the view, and a view
//! that needs more than it holds fails rather than drawing blank patches.

use crate::{TileId, MAX_VIEW_TILES};
use std::collections::HashMap;
use std::io::Cursor;

/// The texture memory a renderer's satellite tiles may hold.
const RASTER_RESIDENCY_BYTES: u64 = 256 * 1024 * 1024;
/// Bytes per decoded texel: RGBA8.
const TEXEL_BYTES: u64 = 4;
/// How much a decoder may allocate per tile texel. A 16-bit RGBA PNG decodes to 8 bytes a texel
/// before it is narrowed, and decoders keep working buffers beside it.
const DECODE_ALLOC_PER_TEXEL: u64 = 16;

/// Bytes of one decoded tile.
fn tile_bytes(tile_size: u16) -> u64 {
    u64::from(tile_size) * u64::from(tile_size) * TEXEL_BYTES
}

/// The most satellite tiles of `tile_size` texels a side that one renderer holds on the GPU. A view
/// needing more cannot draw, so a host checks its largest view against this before it starts.
pub fn raster_tile_capacity(tile_size: u16) -> usize {
    let fits =
        usize::try_from(RASTER_RESIDENCY_BYTES / tile_bytes(tile_size)).unwrap_or(usize::MAX);
    fits.min(2 * MAX_VIEW_TILES)
}

/// A satellite tile's bytes as premultiplied RGBA8, `tile_size` texels a side. Only JPEG and PNG are
/// read, sniffed from the bytes. The image's size is checked against the tile's before its pixels are
/// allocated, so an oversized tile fails without decoding. Tiles are external data, so a bad one fails
/// this tile only.
pub fn decode_raster_tile(bytes: &[u8], tile_size: u16) -> Result<Vec<u8>, String> {
    let format = image::guess_format(bytes)
        .map_err(|error| format!("Satellite tile is not an image: {error}"))?;
    if !matches!(format, image::ImageFormat::Jpeg | image::ImageFormat::Png) {
        return Err(format!("Satellite tile is {format:?}, not JPEG or PNG"));
    }
    let side = u32::from(tile_size);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(side);
    limits.max_image_height = Some(side);
    limits.max_alloc = Some(u64::from(side) * u64::from(side) * DECODE_ALLOC_PER_TEXEL);
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|error| format!("Satellite tile does not decode: {error}"))?;
    if image.width() != side || image.height() != side {
        return Err(format!(
            "Satellite tile is {}x{}, not {side}x{side}",
            image.width(),
            image.height()
        ));
    }
    let mut rgba = image.into_rgba8().into_raw();
    premultiply(&mut rgba);
    Ok(rgba)
}

fn premultiply(rgba: &mut [u8]) {
    for texel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u16::from(texel[3]);
        if alpha != 255 {
            for channel in &mut texel[..3] {
                *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
            }
        }
    }
}

struct RasterTile {
    bind_group: wgpu::BindGroup,
    /// When the tile was loaded, which orders eviction.
    loaded_at: u64,
}

/// A renderer's resident satellite tiles.
pub(crate) struct RasterTiles {
    tile_size: u16,
    capacity: usize,
    sampler: wgpu::Sampler,
    tiles: HashMap<TileId, RasterTile>,
    loads: u64,
}

impl RasterTiles {
    pub(crate) fn new(device: &wgpu::Device, tile_size: u16) -> Self {
        Self {
            tile_size,
            capacity: raster_tile_capacity(tile_size),
            // Clamped, so a tile's edge never samples the opposite edge.
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("satellite tile sampler"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
            tiles: HashMap::new(),
            loads: 0,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) const fn tile_size(&self) -> u16 {
        self.tile_size
    }

    pub(crate) fn contains(&self, tile: TileId) -> bool {
        self.tiles.contains_key(&tile)
    }

    pub(crate) fn bind_group(&self, tile: TileId) -> Option<&wgpu::BindGroup> {
        self.tiles.get(&tile).map(|resident| &resident.bind_group)
    }

    /// Fails when a view of `tiles` tiles cannot be resident at once.
    pub(crate) fn check_view(&self, tiles: usize) -> Result<(), String> {
        if tiles > self.capacity {
            return Err(format!(
                "A view of {tiles} satellite tiles exceeds the {} this renderer holds. Raise the \
                 map's zoom or lower its pitch.",
                self.capacity
            ));
        }
        Ok(())
    }

    /// Puts a tile from [`decode_raster_tile`] on the GPU. At capacity it evicts the oldest tile that
    /// `in_view` does not keep, and fails when the view keeps them all.
    pub(crate) fn insert(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        tile: TileId,
        rgba: &[u8],
        in_view: impl Fn(TileId) -> bool,
    ) -> Result<(), String> {
        if rgba.len() as u64 != tile_bytes(self.tile_size) {
            return Err(format!(
                "A decoded satellite tile has {} bytes, not {}",
                rgba.len(),
                tile_bytes(self.tile_size)
            ));
        }
        if !self.tiles.contains_key(&tile) && self.tiles.len() >= self.capacity {
            let oldest = self
                .tiles
                .iter()
                .filter(|(resident, _)| !in_view(**resident))
                .min_by_key(|(_, resident)| resident.loaded_at)
                .map(|(resident, _)| *resident)
                .ok_or_else(|| {
                    format!(
                        "A view needs more than the {} satellite tiles this renderer holds",
                        self.capacity
                    )
                })?;
            self.tiles.remove(&oldest);
        }
        let side = u32::from(self.tile_size);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("satellite tile"),
            size: wgpu::Extent3d {
                width: side,
                height: side,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            texture.as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(side * TEXEL_BYTES as u32),
                rows_per_image: Some(side),
            },
            wgpu::Extent3d {
                width: side,
                height: side,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("satellite tile"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        self.loads += 1;
        self.tiles.insert(
            tile,
            RasterTile {
                bind_group,
                loaded_at: self.loads,
            },
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::labels::GlyphService;
    use crate::gpu::{GpuMapConfig, GpuMapRenderer, GpuPoolSizes};
    use crate::mercator::world_to_lon_lat;
    use crate::{
        view_tiles, MapCamera, MapDataSource, MapLayers, MapRouteDraw, MapRouteLine, MapRoutePoint,
        MapRouteStyle, MapStyleBuildings, MapStyleId, MapStyleSpec, MapTileSource, MapViewport,
    };
    use image::{ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
    use serde_json::json;
    use std::path::Path;
    use std::sync::Arc;

    const TILE_SIZE: u16 = 256;
    const SATELLITE: MapTileSource = MapTileSource::Satellite {
        max_zoom: 19,
        tile_size: TILE_SIZE,
    };
    const SIDE: u32 = 64;
    /// Where the test views look: the middle of a z14 tile, in world coordinates.
    const CENTRE: (f64, f64) = (8000.5 / 16384.0, 5000.5 / 16384.0);

    /// Serves one red PNG for every satellite tile.
    struct SatelliteSource {
        style: Vec<u8>,
        tile: Vec<u8>,
        glyphs: Arc<GlyphService>,
    }

    impl MapDataSource for SatelliteSource {
        fn style(&self, _: &MapStyleId) -> Result<Vec<u8>, String> {
            Ok(self.style.clone())
        }

        fn tile(&self, source: MapTileSource, _: TileId) -> Result<Vec<u8>, String> {
            assert_eq!(source, SATELLITE);
            Ok(self.tile.clone())
        }

        fn glyphs(&self) -> Arc<GlyphService> {
            self.glyphs.clone()
        }
    }

    fn satellite_style(extra_layers: &[serde_json::Value]) -> Vec<u8> {
        let mut layers = vec![
            json!({ "id": "background", "type": "background", "paint": { "background-color": "#ffffff" } }),
            json!({ "id": "satellite", "type": "raster", "source": "satellite" }),
        ];
        layers.extend_from_slice(extra_layers);
        serde_json::to_vec(&json!({ "version": 8, "layers": layers })).unwrap()
    }

    fn source_with(style: Vec<u8>) -> SatelliteSource {
        let red = encoded(
            RgbImage::from_pixel(u32::from(TILE_SIZE), u32::from(TILE_SIZE), Rgb([255, 0, 0])),
            ImageFormat::Png,
        );
        SatelliteSource {
            style,
            tile: red,
            glyphs: Arc::new(
                GlyphService::open(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fonts/map"))
                    .unwrap(),
            ),
        }
    }

    fn config() -> GpuMapConfig {
        GpuMapConfig {
            spec: MapStyleSpec {
                style: MapStyleId::new("satellite").unwrap(),
                source: SATELLITE,
                layers: MapLayers {
                    buildings: false,
                    labels: true,
                    paths: true,
                    local_names: false,
                },
            },
            viewport: MapViewport::new(SIDE, SIDE, 1.0).unwrap(),
            sample_count: 1,
            style_zoom: 14.0,
            buildings: MapStyleBuildings::None,
        }
    }

    fn texel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
        let at = ((y * SIDE + x) * 4) as usize;
        pixels[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn a_satellite_frame_draws_its_tiles_under_the_route_inside_the_rounded_corners() {
        let source = source_with(satellite_style(&[]));
        let mut renderer =
            GpuMapRenderer::new(config(), GpuPoolSizes::uniform(1), &source).unwrap();
        let (lon, lat) = world_to_lon_lat(CENTRE.0, CENTRE.1);
        let camera = MapCamera::new(lon, lat, 14.0, 0.0, 0.0, 0.0).unwrap();
        let viewport = config().viewport;
        renderer
            .load_view(&view_tiles(SATELLITE, &camera, viewport), &source)
            .unwrap();
        let mut pixels = Vec::new();

        renderer
            .render(&camera, None, None, 0.0, &mut pixels)
            .unwrap();
        assert_eq!(texel(&pixels, SIDE / 2, SIDE / 2), [255, 0, 0, 255]);
        assert_eq!(texel(&pixels, 0, 0), [255, 0, 0, 255]);

        let green = [0.0, 1.0, 0.0, 1.0];
        let route = MapRouteDraw {
            line: Arc::new(
                MapRouteLine::new(
                    [-0.001, 0.001]
                        .map(|offset| MapRoutePoint {
                            world_x: CENTRE.0 + offset,
                            world_y: CENTRE.1,
                            along_metres: 0.0,
                        })
                        .to_vec(),
                )
                .unwrap(),
            ),
            style: MapRouteStyle {
                completed_color: green,
                remaining_color: green,
                width_px: 10.0,
            },
            travelled_metres: 0.0,
        };
        renderer
            .render(&camera, None, Some(&route), 16.0, &mut pixels)
            .unwrap();
        assert_eq!(texel(&pixels, SIDE / 2, SIDE / 2), [0, 255, 0, 255]);
        assert_eq!(texel(&pixels, SIDE / 2, 4), [255, 0, 0, 255]);
        assert_eq!(texel(&pixels, 0, 0), [0, 0, 0, 0]);
    }

    /// A tile of four quarters, each one colour, listed top left, top right, bottom left, bottom right,
    /// as premultiplied RGBA from the shared decoder.
    fn quartered(colours: [Rgba<u8>; 4]) -> Vec<u8> {
        let side = u32::from(TILE_SIZE);
        let image = RgbaImage::from_fn(side, side, |x, y| {
            colours[usize::from(y >= side / 2) * 2 + usize::from(x >= side / 2)]
        });
        decode_raster_tile(&encoded(image, ImageFormat::Png), TILE_SIZE).unwrap()
    }

    #[test]
    fn a_loaded_child_draws_over_its_parent_fallback_which_fills_its_missing_siblings() {
        let zoom = 14.0;
        let level = SATELLITE.data_level(zoom);
        let parent = TileId::new(level - 1, 3 << (level - 4), 5 << (level - 5));
        // The top left child of the parent. Its three siblings are missing.
        let child = TileId::new(level, parent.x * 2, parent.y * 2);
        // Each child spans this many output pixels, and the view is the parent, child by child.
        let child_px = 512.0 * 2_f64.powf(zoom - f64::from(level));
        let side = (2.0 * child_px).round() as u32;
        let config = GpuMapConfig {
            viewport: MapViewport::new(side, side, 1.0).unwrap(),
            ..config()
        };
        let source = source_with(satellite_style(&[]));
        let mut renderer = GpuMapRenderer::new(config, GpuPoolSizes::uniform(1), &source).unwrap();
        let parent_tile = quartered([
            Rgba([0, 0, 255, 255]),
            Rgba([255, 255, 0, 255]),
            Rgba([0, 255, 255, 255]),
            Rgba([255, 0, 255, 255]),
        ]);
        // The bottom right quarter is translucent, over the style's white background.
        let child_tile = quartered([
            Rgba([255, 0, 0, 255]),
            Rgba([0, 255, 0, 255]),
            Rgba([255, 128, 0, 255]),
            Rgba([128, 0, 255, 128]),
        ]);
        for (tile, rgba) in [(parent, &parent_tile), (child, &child_tile)] {
            renderer
                .raster
                .as_mut()
                .unwrap()
                .insert(
                    &renderer.device,
                    &renderer.queue,
                    &renderer.pipelines.pattern_bind_group_layout,
                    tile,
                    rgba,
                    |_| true,
                )
                .unwrap();
        }
        let scale = f64::from(1_u32 << level);
        let centre = (
            f64::from(child.x + 1) / scale,
            f64::from(child.y + 1) / scale,
        );
        let (lon, lat) = world_to_lon_lat(centre.0, centre.1);
        let camera = MapCamera::new(lon, lat, zoom, 0.0, 0.0, 0.0).unwrap();
        let mut pixels = Vec::new();
        renderer
            .render(&camera, None, None, 0.0, &mut pixels)
            .unwrap();

        let at = |x: f64, y: f64| {
            let (x, y) = ((x * child_px) as u32, (y * child_px) as u32);
            let at = ((y * side + x) * 4) as usize;
            <[u8; 4]>::try_from(&pixels[at..at + 4]).unwrap()
        };
        let close = |actual: [u8; 4], expected: [u8; 4]| {
            assert!(
                actual.iter().zip(expected).all(|(a, e)| a.abs_diff(e) <= 2),
                "{actual:?} is not {expected:?}"
            );
        };
        // The child, the right way up, in the parent's top left quarter.
        close(at(0.25, 0.25), [255, 0, 0, 255]);
        close(at(0.75, 0.25), [0, 255, 0, 255]);
        close(at(0.25, 0.75), [255, 128, 0, 255]);
        // Premultiplied purple at half alpha over white: only the background shows through.
        close(at(0.75, 0.75), [191, 127, 255, 255]);
        // The parent where the siblings are missing, up to the child's edges.
        close(at(1.5, 0.5), [255, 255, 0, 255]);
        close(at(0.5, 1.5), [0, 255, 255, 255]);
        close(at(1.5, 1.5), [255, 0, 255, 255]);
        let edge = 4.0 / child_px;
        close(at(1.0 - edge, 0.25), [0, 255, 0, 255]);
        close(at(1.0 + edge, 0.25), [255, 255, 0, 255]);
        close(at(0.25, 1.0 - edge), [255, 128, 0, 255]);
        close(at(0.25, 1.0 + edge), [0, 255, 255, 255]);
    }

    #[test]
    fn a_satellite_view_larger_than_residency_fails_before_loading() {
        let source = source_with(satellite_style(&[]));
        let mut renderer =
            GpuMapRenderer::new(config(), GpuPoolSizes::uniform(1), &source).unwrap();
        let side = 40;
        let tiles: Vec<TileId> = (0..side * side)
            .map(|at| TileId::new(14, 8000 + at % side, 5000 + at / side))
            .collect();
        assert!(tiles.len() > raster_tile_capacity(TILE_SIZE));
        let error = renderer.load_view(&tiles, &source).unwrap_err();
        assert!(error.contains("satellite tiles"), "{error}");
    }

    #[test]
    fn a_satellite_style_with_vector_layers_fails() {
        let fill = json!({
            "id": "water",
            "type": "fill",
            "source": "openmaptiles",
            "source-layer": "water",
            "paint": { "fill-color": "#0000ff" },
        });
        let source = source_with(satellite_style(&[fill]));
        let error = GpuMapRenderer::new(config(), GpuPoolSizes::uniform(1), &source)
            .err()
            .unwrap();
        assert!(error.contains("draws vector layers"), "{error}");
    }

    fn encoded(image: impl Into<image::DynamicImage>, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image.into().write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn a_jpeg_tile_decodes_to_opaque_rgba_of_its_size() {
        let jpeg = encoded(
            RgbImage::from_pixel(256, 256, Rgb([40, 120, 200])),
            ImageFormat::Jpeg,
        );
        let rgba = decode_raster_tile(&jpeg, 256).unwrap();
        assert_eq!(rgba.len(), 256 * 256 * 4);
        assert!(rgba.as_chunks::<4>().0.iter().all(|texel| texel[3] == 255));
        let first = &rgba[..4];
        assert!(
            first[0].abs_diff(40) <= 3 && first[2].abs_diff(200) <= 3,
            "{first:?}"
        );
    }

    #[test]
    fn a_png_tile_decodes_premultiplied() {
        let png = encoded(
            RgbaImage::from_pixel(4, 4, Rgba([200, 100, 50, 128])),
            ImageFormat::Png,
        );
        let rgba = decode_raster_tile(&png, 4).unwrap();
        assert_eq!(&rgba[..4], &[100, 50, 25, 128]);
    }

    #[test]
    fn a_tile_of_another_size_fails() {
        let smaller = encoded(RgbImage::new(128, 128), ImageFormat::Png);
        assert!(decode_raster_tile(&smaller, 256).is_err());
        let larger = encoded(RgbImage::new(512, 512), ImageFormat::Png);
        assert!(decode_raster_tile(&larger, 256).is_err());
    }

    #[test]
    fn only_jpeg_and_png_decode() {
        assert!(decode_raster_tile(b"GIF89a\x04\x00\x04\x00\x00\x00\x00;", 4).is_err());
        assert!(decode_raster_tile(b"not an image", 4).is_err());
        let png = encoded(RgbImage::new(4, 4), ImageFormat::Png);
        assert!(decode_raster_tile(&png[..png.len() / 2], 4).is_err());
    }

    #[test]
    fn residency_holds_a_largest_view_of_small_tiles_and_a_bounded_number_of_large_ones() {
        assert_eq!(raster_tile_capacity(256), 2 * MAX_VIEW_TILES);
        assert_eq!(raster_tile_capacity(512), 256);
    }
}
