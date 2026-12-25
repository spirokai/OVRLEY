//! The installed map styles, and `MapData`: the shell's map source, with them and the tile service.
//!
//! At startup every `*.json` in the build's `map-styles` folder, then in the user's
//! `Documents/OVRLEY/map-styles`, is read with [`read_style_file`], its id the file name in
//! lowercase. Every bundled style must install, the one a new map widget draws among them, or the
//! app does not start: they ship with it. A user style that doesn't install is logged and left out,
//! and so is one whose id is already installed, so a bundled style always means the same map.
//! Nothing is read again until the next start.
//!
//! The default style lists first, so it is also what a widget naming a missing style draws. The rest
//! list by label, bundled before the user's.
//!
//! With a valid `satellite.json` (see `satellite_config`) one more style lists last: `satellite`,
//! generated here, drawing the provider's raster tiles. An invalid provider or an already installed
//! `satellite` style leaves the vector registry unchanged and is reported to the user. The generated
//! document never holds the provider URL: the preview reads the tiles from the local server.

use crate::map_tile_service::{MapTileService, TileCoordinates};
use crate::satellite_config::{self, SatelliteConfig};
use ovrley_map::gpu::labels::GlyphService;
use ovrley_map::{
    read_style_file, MapDataSource, MapSource, MapStyleBuildings, MapStyleCatalog, MapStyleId,
    MapStyleInfo, MapTileSource, TileId, VECTOR_SOURCE,
};
use ovrley_widgets::model::standard_widgets::default_map_style;
use serde_json::{json, Value as Json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The id of the style `satellite.json` installs.
const SATELLITE_STYLE: &str = "satellite";
/// The raster source the satellite style draws from.
const SATELLITE_SOURCE: &str = "satellite";

const ATTRIBUTION: &str = "<a href=\"https://openfreemap.org\">OpenFreeMap</a> <a href=\"https://www.openmaptiles.org/\">&copy; OpenMapTiles</a> Data from <a href=\"https://www.openstreetmap.org/copyright\">OpenStreetMap</a>";

/// Where installed styles are read from.
pub(crate) struct MapStyleDirs {
    /// Shipped with the build. It must exist.
    pub(crate) bundled: PathBuf,
    /// The user's own. It is created when missing, so there is somewhere to put them.
    pub(crate) user: PathBuf,
}

pub(crate) struct MapStyleRegistry {
    catalog: MapStyleCatalog,
    /// Each installed style's document, as its file holds it.
    documents: HashMap<MapStyleId, Json>,
}

impl MapStyleRegistry {
    /// Fails when a bundled vector style can't be read or doesn't install, or the default isn't bundled.
    pub(crate) fn load(dirs: &MapStyleDirs) -> Result<Self, String> {
        let mut documents = HashMap::new();
        let mut bundled = Vec::new();
        for path in read_dir(&dirs.bundled)? {
            let (info, document) = read_style(&path).map_err(|reason| {
                format!(
                    "Bundled map style {} does not install: {reason}",
                    path.display()
                )
            })?;
            documents.insert(info.id.clone(), document);
            bundled.push(info);
        }

        if let Err(error) = fs::create_dir_all(&dirs.user) {
            log::warn!(
                "Map styles in {} are not read: {error}",
                dirs.user.display()
            );
        }
        let mut user = Vec::new();
        for path in read_dir(&dirs.user).unwrap_or_else(|error| {
            log::warn!("{error}");
            Vec::new()
        }) {
            let not_installed = |reason: &str| {
                log::warn!("Map style {} is not installed: {reason}", path.display());
            };
            match read_style(&path) {
                Err(reason) => not_installed(&reason),
                Ok((info, _)) if documents.contains_key(&info.id) => {
                    not_installed(&format!("{} is already installed", info.id))
                }
                Ok((info, document)) => {
                    documents.insert(info.id.clone(), document);
                    user.push(info);
                }
            }
        }

        let by_label = |a: &MapStyleInfo, b: &MapStyleInfo| {
            a.label
                .cmp(&b.label)
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        };
        bundled.sort_by(by_label);
        user.sort_by(by_label);
        let default = bundled
            .iter()
            .position(|style| &style.id == default_map_style())
            .ok_or_else(|| {
                format!(
                    "The build has no {} map style, which new map widgets draw",
                    default_map_style()
                )
            })?;
        let default = bundled.remove(default);
        Ok(Self {
            // Two bundled files may differ only in case: then they share an id, and this fails.
            catalog: MapStyleCatalog::new(
                std::iter::once(default)
                    .chain(bundled)
                    .chain(user)
                    .collect(),
            )?,
            documents,
        })
    }

    /// Returns a provider only if its style was installed, so the tile service uses the same decision.
    /// A missing file is silent; any other failure is reported without modifying the vector registry.
    pub(crate) fn load_satellite(
        &mut self,
        path: &Path,
        report_error: impl FnOnce(String),
    ) -> Option<SatelliteConfig> {
        satellite_config::load(path)
            .and_then(|config| {
                if let Some(config) = &config {
                    let info = satellite_style_info(config);
                    if self.documents.contains_key(&info.id) {
                        return Err(format!(
                            "Satellite map config {} conflicts with the installed vector style \
                             {SATELLITE_STYLE}. Rename the conflicting map style file or remove satellite.json.",
                            path.display()
                        ));
                    }
                    let id = info.id.clone();
                    self.catalog = MapStyleCatalog::new(
                        self.catalog.styles().iter().cloned().chain([info]).collect(),
                    )?;
                    self.documents.insert(id, satellite_style_document(config));
                }
                Ok(config)
            })
            .unwrap_or_else(|error| {
                report_error(error);
                None
            })
    }

    pub(crate) fn catalog(&self) -> &MapStyleCatalog {
        &self.catalog
    }

    /// The style as the preview's MapLibre reads it: its tiles from the local tile service, vector
    /// tiles from `tile_url_template` at the zooms it serves and satellite tiles from
    /// `satellite_tile_url_template`. `None` when `id` isn't installed.
    pub(crate) fn served(
        &self,
        id: &str,
        tile_url_template: &str,
        satellite_tile_url_template: &str,
    ) -> Option<Vec<u8>> {
        let id = MapStyleId::new(id).ok()?;
        let mut style = self.documents.get(&id)?.clone();
        let info = self.catalog.styles().iter().find(|style| style.id == id)?;
        match info.source {
            MapTileSource::Vector => {
                let source = style["sources"][VECTOR_SOURCE]
                    .as_object_mut()
                    .expect("an installed style draws from an openmaptiles source");
                source.remove("url");
                source.insert("tiles".into(), json!([tile_url_template]));
                source.insert("minzoom".into(), json!(0));
                source.insert("maxzoom".into(), json!(14));
                source.insert("attribution".into(), json!(ATTRIBUTION));
            }
            MapTileSource::Satellite { .. } => {
                style["sources"][SATELLITE_SOURCE]
                    .as_object_mut()
                    .expect("the satellite style draws from its raster source")
                    .insert("tiles".into(), json!([satellite_tile_url_template]));
            }
        }
        Some(serde_json::to_vec(&style).expect("a JSON document serializes"))
    }
}

/// Every `*.json` in `dir`, by file name.
fn read_dir(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(dir)
        .map_err(|error| format!("Map styles in {} are not readable: {error}", dir.display()))?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
        })
        .collect();
    files.sort();
    Ok(files)
}

/// The style in `path` with its document, or why it doesn't install.
fn read_style(path: &Path) -> Result<(MapStyleInfo, Json), String> {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or("its file name is not UTF-8")?;
    let id = MapStyleId::new(&stem.to_ascii_lowercase())?;
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    read_style_file(id, &bytes).map_err(|errors| errors.join("; "))
}

fn satellite_style_info(config: &SatelliteConfig) -> MapStyleInfo {
    MapStyleInfo {
        id: MapStyleId::new(SATELLITE_STYLE).expect("the satellite style id is well formed"),
        label: "Satellite".to_string(),
        background: [0, 0, 0],
        buildings: MapStyleBuildings::None,
        source: config.source(),
        attribution: config.attribution().to_string(),
    }
}

/// The satellite style: a black background under the provider's raster tiles. Without `tiles`, which
/// only the preview's copy gets, pointing at the local server.
fn satellite_style_document(config: &SatelliteConfig) -> Json {
    json!({
        "version": 8,
        "name": "Satellite",
        "sources": {
            SATELLITE_SOURCE: {
                "type": "raster",
                "tileSize": config.tile_size(),
                "minzoom": 0,
                "maxzoom": config.max_zoom(),
                // MapLibre reads attribution as HTML; the configured one is plain text.
                "attribution": escape_html(config.attribution()),
            },
        },
        "layers": [
            { "id": "background", "type": "background", "paint": { "background-color": "#000000" } },
            { "id": SATELLITE_SOURCE, "type": "raster", "source": SATELLITE_SOURCE },
        ],
    })
}

fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// Everything a map's bytes come from: the installed styles, the tile service and the bundled fonts'
/// glyphs.
#[derive(Clone)]
pub(crate) struct MapData {
    styles: Arc<MapStyleRegistry>,
    tiles: MapTileService,
    glyphs: Arc<GlyphService>,
}

impl MapData {
    pub(crate) fn new(
        styles: MapStyleRegistry,
        tiles: MapTileService,
        glyphs: Arc<GlyphService>,
    ) -> Self {
        Self {
            styles: Arc::new(styles),
            tiles,
            glyphs,
        }
    }

    pub(crate) fn registry(&self) -> &MapStyleRegistry {
        &self.styles
    }

    pub(crate) fn tiles(&self) -> &MapTileService {
        &self.tiles
    }

    /// The bundled map font file `name`, for the preview's decode workers, which lay labels out with the
    /// same glyph service export uses.
    pub(crate) fn font_file(&self, name: &str) -> Option<Vec<u8>> {
        self.glyphs.font_file(name).map(<[u8]>::to_vec)
    }

    /// What a render's maps draw from.
    pub(crate) fn map_source(&self) -> MapSource {
        MapSource {
            styles: self.styles.catalog.clone(),
            data: Arc::new(self.clone()),
        }
    }
}

impl MapDataSource for MapData {
    fn style(&self, style: &MapStyleId) -> Result<Vec<u8>, String> {
        let document = self
            .styles
            .documents
            .get(style)
            .ok_or_else(|| format!("Map style {style} is not installed"))?;
        Ok(serde_json::to_vec(document).expect("a JSON document serializes"))
    }

    fn tile(&self, source: MapTileSource, tile: TileId) -> Result<Vec<u8>, String> {
        let coordinates = u32::try_from(tile.x)
            .ok()
            .zip(u32::try_from(tile.y).ok())
            .and_then(|(x, y)| TileCoordinates::for_source(source, u32::from(tile.z), x, y))
            .ok_or_else(|| {
                format!(
                    "Map tile {}/{}/{} is not served by its source",
                    tile.z, tile.x, tile.y
                )
            })?;
        self.tiles
            .resolve(source, coordinates)
            .map(|payload| payload.bytes)
    }

    fn glyphs(&self) -> Arc<GlyphService> {
        self.glyphs.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn bundled_dir() -> PathBuf {
        crate::runtime_paths::source_repo_root()
            .join("assets")
            .join("map-styles")
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ovrley-map-styles-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn style(name: Option<&str>) -> Json {
        let mut style = json!({
            "version": 8,
            "sources": { "openmaptiles": { "type": "vector", "url": "https://example.com/tiles.json" } },
            "layers": [{ "id": "bg", "type": "background", "paint": { "background-color": "#102030" } }],
        });
        if let Some(name) = name {
            style["name"] = json!(name);
        }
        style
    }

    fn write(dir: &Path, file: &str, style: Json) {
        fs::write(dir.join(file), serde_json::to_vec(&style).unwrap()).unwrap()
    }

    fn load(bundled: &Path, user: &Path) -> Result<MapStyleRegistry, String> {
        MapStyleRegistry::load(&MapStyleDirs {
            bundled: bundled.to_path_buf(),
            user: user.to_path_buf(),
        })
    }

    /// Writes a valid `satellite.json` and returns its path.
    fn write_satellite_config(dir: &Path) -> PathBuf {
        let path = dir.join("satellite.json");
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "tile_url": "https://imagery.example.com/secret-path/{z}/{y}/{x}.jpg",
                "tile_size": 256,
                "max_zoom": 18,
                "attribution": "Imagery <Example> & Co",
            }))
            .unwrap(),
        )
        .unwrap();
        path
    }

    fn ids(registry: &MapStyleRegistry) -> Vec<&str> {
        registry
            .catalog()
            .styles()
            .iter()
            .map(|style| style.id.as_str())
            .collect()
    }

    #[test]
    fn the_bundled_styles_install_with_the_default_first() {
        let user = temp_dir("bundled");
        let registry = load(&bundled_dir(), &user).unwrap();
        assert_eq!(default_map_style().as_str(), "liberty");
        assert_eq!(
            ids(&registry),
            ["liberty", "bright", "dark", "fiord", "positron"]
        );
        fs::remove_dir_all(user).unwrap();
    }

    #[test]
    fn user_styles_install_after_the_bundled_ones_unless_they_fail_or_collide() {
        let (bundled, user) = (temp_dir("ordered-bundled"), temp_dir("ordered-user"));
        write(&bundled, "zulu.json", style(Some("Alpha")));
        write(&bundled, "liberty.json", style(Some("Liberty")));
        write(&user, "Beta.json", style(None));
        write(&user, "Liberty.json", style(Some("Mine")));
        write(&user, "my style.json", style(None));
        write(&user, "broken.json", json!({ "version": 8 }));
        fs::write(user.join("notes.txt"), "not a style").unwrap();

        let registry = load(&bundled, &user).unwrap();
        assert_eq!(ids(&registry), ["liberty", "zulu", "beta"]);
        assert_eq!(registry.catalog().styles()[2].label, "beta");
        assert!(registry
            .catalog()
            .styles()
            .iter()
            .all(|style| style.background == [0x10, 0x20, 0x30]));
        fs::remove_dir_all(bundled).unwrap();
        fs::remove_dir_all(user).unwrap();
    }

    #[test]
    fn a_bundled_style_that_does_not_install_or_a_missing_default_stops_the_load() {
        let (bundled, user) = (temp_dir("strict-bundled"), temp_dir("strict-user"));
        write(&bundled, "zulu.json", style(None));
        assert!(load(&bundled, &user)
            .err()
            .unwrap()
            .contains("no liberty map style"));

        write(&bundled, "liberty.json", style(None));
        write(&bundled, "broken.json", json!({ "version": 8 }));
        assert!(load(&bundled, &user)
            .err()
            .unwrap()
            .contains("broken.json does not install"));
        fs::remove_dir_all(bundled).unwrap();
        fs::remove_dir_all(user).unwrap();
    }

    #[test]
    fn a_missing_user_folder_is_created_and_a_missing_bundled_one_fails() {
        let root = temp_dir("folders");
        let user = root.join("user");
        load(&bundled_dir(), &user).unwrap();
        assert!(user.is_dir());
        assert!(load(&root.join("missing"), &user).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_served_style_reads_its_tiles_from_the_local_service() {
        let user = temp_dir("served");
        let registry = load(&bundled_dir(), &user).unwrap();
        let served: Json = serde_json::from_slice(
            &registry
                .served(
                    "liberty",
                    "http://127.0.0.1:1/tiles/{z}/{x}/{y}.pbf",
                    "http://127.0.0.1:1/satellite-tiles/{z}/{x}/{y}",
                )
                .unwrap(),
        )
        .unwrap();
        let source = &served["sources"][VECTOR_SOURCE];
        assert_eq!(
            source["tiles"][0],
            "http://127.0.0.1:1/tiles/{z}/{x}/{y}.pbf"
        );
        assert!(source.get("url").is_none());
        assert!(registry.served("unknown", "x", "y").is_none());
        assert!(registry.served("Liberty", "x", "y").is_none());
        assert!(registry.served(SATELLITE_STYLE, "x", "y").is_none());
        fs::remove_dir_all(user).unwrap();
    }

    #[test]
    fn an_invalid_satellite_config_reports_why_and_leaves_vector_styles_installed() {
        let root = temp_dir("invalid-satellite");
        let path = root.join("satellite.json");
        let user = root.join("map-styles");
        fs::create_dir(&user).unwrap();
        write(&user, "custom.json", style(None));
        let mut registry = load(&bundled_dir(), &user).unwrap();
        assert!(registry
            .load_satellite(&path, |error| panic!("{error}"))
            .is_none());

        fs::write(&path, b"{ not JSON").unwrap();
        let mut warnings = Vec::new();
        assert!(registry
            .load_satellite(&path, |error| warnings.push(error))
            .is_none());
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("satellite.json is invalid"),
            "{}",
            warnings[0]
        );
        assert!(warnings[0].contains("line 1"), "{}", warnings[0]);

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(registry
            .load_satellite(&path, |error| warnings.push(error))
            .is_none());
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings[1].contains("satellite.json is not readable"),
            "{}",
            warnings[1]
        );

        assert_eq!(
            ids(&registry),
            ["liberty", "bright", "dark", "fiord", "positron", "custom"]
        );
        assert!(registry.served("liberty", "vector", "unused").is_some());
        assert!(registry.served("custom", "vector", "unused").is_some());
        assert!(registry
            .served(SATELLITE_STYLE, "vector", "unused")
            .is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn satellite_json_installs_a_generated_satellite_style_last() {
        let (user, config_dir) = (temp_dir("satellite"), temp_dir("satellite-config"));
        let mut registry = load(&bundled_dir(), &user).unwrap();
        let path = write_satellite_config(&config_dir);
        assert!(registry
            .load_satellite(&path, |error| panic!("{error}"))
            .is_some());
        assert_eq!(
            ids(&registry),
            [
                "liberty",
                "bright",
                "dark",
                "fiord",
                "positron",
                "satellite"
            ]
        );
        let info = &registry.catalog().styles()[5];
        assert!(
            info.source
                == MapTileSource::Satellite {
                    max_zoom: 18,
                    tile_size: 256
                }
        );
        assert_eq!(info.attribution, "Imagery <Example> & Co");
        assert_eq!(info.label, "Satellite");
        assert!(registry
            .catalog()
            .styles()
            .iter()
            .take(5)
            .all(|style| style.source == MapTileSource::Vector));

        let native = &registry.documents[&MapStyleId::new(SATELLITE_STYLE).unwrap()];
        let source = &native["sources"][SATELLITE_SOURCE];
        assert_eq!(source["type"], "raster");
        assert_eq!(source["tileSize"], 256);
        assert_eq!(source["maxzoom"], 18);
        assert_eq!(source["attribution"], "Imagery &lt;Example&gt; &amp; Co");
        assert!(source.get("tiles").is_none());
        assert_eq!(native["layers"][1]["type"], "raster");
        assert_eq!(native["layers"][1]["source"], SATELLITE_SOURCE);

        let served = registry
            .served(
                SATELLITE_STYLE,
                "http://127.0.0.1:1/tiles/{z}/{x}/{y}.pbf",
                "http://127.0.0.1:1/satellite-tiles/{z}/{x}/{y}",
            )
            .unwrap();
        let served_text = String::from_utf8(served.clone()).unwrap();
        assert!(!served_text.contains("imagery.example.com"));
        assert!(!served_text.contains("secret-path"));
        let served: Json = serde_json::from_slice(&served).unwrap();
        assert_eq!(
            served["sources"][SATELLITE_SOURCE]["tiles"][0],
            "http://127.0.0.1:1/satellite-tiles/{z}/{x}/{y}"
        );
        // Vector styles keep their own source untouched by the satellite one.
        let liberty: Json = serde_json::from_slice(
            &registry
                .served(
                    "liberty",
                    "http://127.0.0.1:1/tiles/{z}/{x}/{y}.pbf",
                    "http://127.0.0.1:1/satellite-tiles/{z}/{x}/{y}",
                )
                .unwrap(),
        )
        .unwrap();
        assert!(liberty["sources"].get(SATELLITE_SOURCE).is_none());
        fs::remove_dir_all(user).unwrap();
        fs::remove_dir_all(config_dir).unwrap();
    }

    #[test]
    fn a_vector_style_named_satellite_takes_precedence_and_reports_the_conflict() {
        let (bundled, user, config_dir) = (
            temp_dir("satellite-id-bundled"),
            temp_dir("satellite-id-user"),
            temp_dir("satellite-id-config"),
        );
        write(&bundled, "liberty.json", style(None));
        write(&user, "Satellite.json", style(Some("Mine")));
        let dirs = MapStyleDirs {
            bundled: bundled.clone(),
            user: user.clone(),
        };

        let mut registry = MapStyleRegistry::load(&dirs).unwrap();
        let path = write_satellite_config(&config_dir);
        let mut warnings = Vec::new();
        assert!(registry
            .load_satellite(&path, |error| warnings.push(error))
            .is_none());
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("conflicts with the installed vector style satellite"),
            "{}",
            warnings[0]
        );
        assert_eq!(ids(&registry), ["liberty", "satellite"]);
        let mine = &registry.catalog().styles()[1];
        assert_eq!(mine.label, "Mine");
        assert!(mine.source == MapTileSource::Vector);
        let served: Json = serde_json::from_slice(
            &registry
                .served(
                    SATELLITE_STYLE,
                    "http://127.0.0.1:1/tiles/{z}/{x}/{y}.pbf",
                    "unused",
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            served["sources"][VECTOR_SOURCE]["tiles"][0],
            "http://127.0.0.1:1/tiles/{z}/{x}/{y}.pbf"
        );

        fs::remove_file(user.join("Satellite.json")).unwrap();
        write(&bundled, "satellite.json", style(None));
        let mut registry = MapStyleRegistry::load(&dirs).unwrap();
        assert!(registry
            .load_satellite(&path, |error| warnings.push(error))
            .is_none());
        assert_eq!(warnings[1], warnings[0]);
        assert_eq!(ids(&registry), ["liberty", "satellite"]);
        assert!(registry.catalog().styles()[1].source == MapTileSource::Vector);
        fs::remove_dir_all(bundled).unwrap();
        fs::remove_dir_all(user).unwrap();
        fs::remove_dir_all(config_dir).unwrap();
    }
}
