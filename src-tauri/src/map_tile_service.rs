//! On-demand OpenFreeMap vector tile and optional satellite raster tile fetching with persistent
//! cache storage. The styles that read these tiles are installed at startup: see `map_styles`.
//!
//! This module is the sole owner of tile coordinate validation, upstream tile
//! requests, and the on-disk tile cache. The loopback server only delegates
//! matching requests here and turns the result into a local HTTP response.
//!
//! Both sources share one cache budget, eviction and maintenance gate, but each has its own cache
//! namespace, file extension and in-flight requests. Raster tiles differ from vector tiles:
//!
//! - Only a fresh cached raster tile is served. A stale one is discarded and fetched again without
//!   conditional headers, so a 304 is an error, and nothing stale is served when the upstream fails.
//! - Their `Cache-Control` is canonicalized before the cache policy reads it: directive names in
//!   lowercase, all values in one header, and `no-store` in place of one it can't read safely.
//! - Their upstream may not redirect, a response is limited in size before it is read, and it is
//!   decoded once before it is cached or served.
//! - Fetch errors never carry the upstream URL.

use crate::satellite_config::SatelliteConfig;
use http_cache_semantics::{AfterResponse, BeforeRequest, CachePolicy};
use ovrley_map::{MapTileSource, MAX_TILE_ZOOM};
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, CACHE_CONTROL, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::Hash;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

pub(crate) const OPENFREEMAP_TILE_URL: &str =
    "https://tiles.openfreemap.org/planet/latest/{z}/{x}/{y}.pbf";
pub(crate) const OPENFREEMAP_CACHE_NAMESPACE: &str = "openfreemap-planet";
/// The satellite cache namespace's prefix. Its tile size completes it, so tiles validated at another
/// size are never served. A changed provider URL fails the cached policy's request match instead.
const SATELLITE_CACHE_NAMESPACE: &str = "satellite";
/// Deepest zoom the vector tiles exist at. Views overzoom from there.
const VECTOR_MAX_ZOOM: u8 = 14;
const VECTOR_TILE_CONTENT_TYPE: &str = "application/vnd.mapbox-vector-tile";
const VECTOR_PAYLOAD_EXTENSION: &str = "pbf";
const RASTER_PAYLOAD_EXTENSION: &str = "raster";
/// Largest raster tile response read from the upstream.
const MAX_RASTER_TILE_BYTES: u64 = 4 * MIB;
const MIB: u64 = 1024 * 1024;
const TILE_CACHE_LIMIT_STEP: u64 = 128 * MIB;
pub(crate) const DEFAULT_TILE_CACHE_LIMIT: u64 = 4 * TILE_CACHE_LIMIT_STEP;
const MIN_TILE_CACHE_LIMIT: u64 = TILE_CACHE_LIMIT_STEP;
const MAX_TILE_CACHE_LIMIT: u64 = 40 * TILE_CACHE_LIMIT_STEP;

/// The cache's current size and its configurable limit bounds and step, in bytes.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TileCacheUsage {
    used_bytes: u64,
    limit_bytes: u64,
    min_limit_bytes: u64,
    max_limit_bytes: u64,
    limit_step_bytes: u64,
}

/// Accepts a user-configured cache limit only on a step inside the supported bounds.
pub(crate) fn validate_tile_cache_limit(limit: u64) -> Result<u64, String> {
    if !(MIN_TILE_CACHE_LIMIT..=MAX_TILE_CACHE_LIMIT).contains(&limit)
        || limit % TILE_CACHE_LIMIT_STEP != 0
    {
        return Err(format!(
            "Map tile cache limit {limit} must be a multiple of {TILE_CACHE_LIMIT_STEP} between {MIN_TILE_CACHE_LIMIT} and {MAX_TILE_CACHE_LIMIT} bytes"
        ));
    }
    Ok(limit)
}

#[derive(Clone)]
pub(crate) struct MapTileService {
    cache_root: PathBuf,
    vector: TileUpstream,
    satellite: Option<TileUpstream>,
    in_flight: Arc<Mutex<HashMap<(MapTileSource, TileCoordinates), Arc<InFlightTile>>>>,
    maintenance: Arc<CacheMaintenance>,
}

/// One upstream: the source it serves, where its tiles come from and where they are cached.
#[derive(Clone)]
struct TileUpstream {
    source: MapTileSource,
    url_template: String,
    cache_namespace: String,
    client: Client,
}

/// A tile a source serves: on the grid, and no deeper than the source's deepest zoom.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(crate) struct TileCoordinates {
    zoom: u8,
    x: u32,
    y: u32,
}

impl TileCoordinates {
    /// The tile at `zoom/x/y` when `source` serves it.
    pub(crate) fn for_source(source: MapTileSource, zoom: u32, x: u32, y: u32) -> Option<Self> {
        let max_zoom = match source {
            MapTileSource::Vector => VECTOR_MAX_ZOOM,
            MapTileSource::Satellite { max_zoom, .. } => max_zoom,
        };
        if zoom > u32::from(max_zoom) {
            return None;
        }
        let coordinate_limit = 1_u32 << zoom;
        (x < coordinate_limit && y < coordinate_limit).then_some(Self {
            zoom: zoom as u8,
            x,
            y,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedTileMetadata {
    version: u8,
    cache_namespace: String,
    zoom: u8,
    x: u32,
    y: u32,
    content_length: usize,
    policy: CachePolicy,
    /// Present on raster tiles only, so vector metadata keeps its shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    raster_format: Option<RasterFormat>,
}

/// The raster encodings a satellite upstream may answer with.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RasterFormat {
    Jpeg,
    Png,
}

impl RasterFormat {
    fn from_content_type(headers: &HeaderMap) -> Option<Self> {
        let media_type = headers
            .get(CONTENT_TYPE)?
            .to_str()
            .ok()?
            .split(';')
            .next()?
            .trim()
            .to_ascii_lowercase();
        match media_type.as_str() {
            "image/jpeg" => Some(Self::Jpeg),
            "image/png" => Some(Self::Png),
            _ => None,
        }
    }

    fn content_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }

    fn signature(self) -> &'static [u8] {
        match self {
            Self::Jpeg => &[0xFF, 0xD8, 0xFF],
            Self::Png => b"\x89PNG\r\n\x1a\n",
        }
    }
}

/// What the local server answers a tile with: a vector tile, or the raster's own encoding.
fn served_content_type(raster_format: Option<RasterFormat>) -> &'static str {
    raster_format.map_or(VECTOR_TILE_CONTENT_TYPE, RasterFormat::content_type)
}

struct CachedTile {
    payload: Vec<u8>,
    metadata: CachedTileMetadata,
}

struct InFlightTile {
    result: Mutex<Option<Result<TilePayload, String>>>,
    ready: Condvar,
}

#[derive(Clone)]
pub(crate) struct TilePayload {
    pub(crate) bytes: Vec<u8>,
    pub(crate) cache_status: TileCacheStatus,
    pub(crate) content_type: &'static str,
}

#[derive(Clone, Copy)]
pub(crate) enum TileCacheStatus {
    Hit,
    Miss,
    Revalidated,
    Refreshed,
    Stale,
}

impl TileCacheStatus {
    pub(crate) fn as_header_value(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Miss => "miss",
            Self::Revalidated => "revalidated",
            Self::Refreshed => "refreshed",
            Self::Stale => "stale",
        }
    }
}

struct CacheMaintenance {
    gate: RwLock<()>,
    accounting: Mutex<CacheAccounting>,
}

struct CacheAccounting {
    total_size: u64,
    limit: u64,
    entries: HashMap<PathBuf, u64>,
}

struct ResolveOutcome {
    payload: Vec<u8>,
    persistent_write: bool,
    cache_status: TileCacheStatus,
    content_type: &'static str,
}

struct PersistentEntry {
    paths: CachePaths,
    size: u64,
    modified: SystemTime,
}

impl TileUpstream {
    fn new(
        source: MapTileSource,
        url_template: String,
        cache_namespace: String,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Result<Self, String> {
        if !["{z}", "{x}", "{y}"]
            .iter()
            .all(|token| url_template.contains(token))
        {
            return Err("Tile source URL must contain {z}, {x}, and {y} placeholders".to_string());
        }
        if cache_namespace.is_empty()
            || !cache_namespace
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(
                "Tile cache namespace must contain only ASCII letters, digits, '-' or '_'"
                    .to_string(),
            );
        }

        let user_agent = format!(
            "OVRLEY/{} (+https://www.ovrley.cc)",
            env!("CARGO_PKG_VERSION")
        );
        let mut client = Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .user_agent(user_agent);
        if matches!(source, MapTileSource::Satellite { .. }) {
            // A redirect would leave the configured host.
            client = client.redirect(reqwest::redirect::Policy::none());
        }
        let client = client
            .build()
            .map_err(|error| format!("Failed to create tile HTTP client: {error}"))?;
        Ok(Self {
            source,
            url_template,
            cache_namespace,
            client,
        })
    }

    fn payload_extension(&self) -> &'static str {
        match self.source {
            MapTileSource::Vector => VECTOR_PAYLOAD_EXTENSION,
            MapTileSource::Satellite { .. } => RASTER_PAYLOAD_EXTENSION,
        }
    }
}

/// Where satellite tiles come from: `satellite.json`'s provider, or a test server.
struct SatelliteUpstreamConfig {
    url_template: String,
    max_zoom: u8,
    tile_size: u16,
}

impl MapTileService {
    #[cfg(test)]
    pub(crate) fn new(
        cache_root: PathBuf,
        source_url: String,
        cache_namespace: String,
    ) -> Result<Self, String> {
        Self::with_timeouts(
            cache_root,
            source_url,
            cache_namespace,
            None,
            Duration::from_secs(5),
            Duration::from_secs(15),
            DEFAULT_TILE_CACHE_LIMIT,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_timeouts(
        cache_root: PathBuf,
        source_url: String,
        cache_namespace: String,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Result<Self, String> {
        Self::with_timeouts(
            cache_root,
            source_url,
            cache_namespace,
            None,
            connect_timeout,
            request_timeout,
            DEFAULT_TILE_CACHE_LIMIT,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_cache_limit(
        cache_root: PathBuf,
        source_url: String,
        cache_namespace: String,
        cache_limit: u64,
    ) -> Result<Self, String> {
        Self::with_timeouts(
            cache_root,
            source_url,
            cache_namespace,
            None,
            Duration::from_secs(5),
            Duration::from_secs(15),
            cache_limit,
        )
    }

    /// A service with a satellite upstream at `satellite_url`, which tests serve over plain HTTP.
    #[cfg(test)]
    pub(crate) fn new_with_satellite(
        cache_root: PathBuf,
        vector_url: String,
        satellite_url: String,
        max_zoom: u8,
        tile_size: u16,
        cache_limit: u64,
    ) -> Result<Self, String> {
        Self::with_timeouts(
            cache_root,
            vector_url,
            OPENFREEMAP_CACHE_NAMESPACE.to_string(),
            Some(SatelliteUpstreamConfig {
                url_template: satellite_url,
                max_zoom,
                tile_size,
            }),
            Duration::from_secs(5),
            Duration::from_secs(15),
            cache_limit,
        )
    }

    fn with_timeouts(
        cache_root: PathBuf,
        source_url: String,
        cache_namespace: String,
        satellite: Option<SatelliteUpstreamConfig>,
        connect_timeout: Duration,
        request_timeout: Duration,
        cache_limit: u64,
    ) -> Result<Self, String> {
        let vector = TileUpstream::new(
            MapTileSource::Vector,
            source_url,
            cache_namespace,
            connect_timeout,
            request_timeout,
        )?;
        let satellite = satellite
            .map(|config| {
                TileUpstream::new(
                    MapTileSource::Satellite {
                        max_zoom: config.max_zoom,
                        tile_size: config.tile_size,
                    },
                    config.url_template,
                    format!("{SATELLITE_CACHE_NAMESPACE}-{}", config.tile_size),
                    connect_timeout,
                    request_timeout,
                )
            })
            .transpose()?;

        let service = Self {
            cache_root,
            vector,
            satellite,
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            maintenance: Arc::new(CacheMaintenance {
                gate: RwLock::new(()),
                accounting: Mutex::new(CacheAccounting {
                    total_size: 0,
                    limit: cache_limit,
                    entries: HashMap::new(),
                }),
            }),
        };
        service.initialize_cache()?;
        Ok(service)
    }

    pub(crate) fn for_application_cache(
        application_cache: PathBuf,
        cache_limit: u64,
        satellite: Option<&SatelliteConfig>,
    ) -> Result<Self, String> {
        Self::with_timeouts(
            application_cache.join("tiles"),
            OPENFREEMAP_TILE_URL.to_string(),
            OPENFREEMAP_CACHE_NAMESPACE.to_string(),
            satellite.map(|config| SatelliteUpstreamConfig {
                url_template: config.tile_url().to_string(),
                max_zoom: config.max_zoom(),
                tile_size: config.tile_size(),
            }),
            Duration::from_secs(5),
            Duration::from_secs(15),
            validate_tile_cache_limit(cache_limit)?,
        )
    }

    /// The configured satellite source, `None` without `satellite.json`.
    pub(crate) fn satellite_source(&self) -> Option<MapTileSource> {
        self.satellite.as_ref().map(|upstream| upstream.source)
    }

    fn upstream(&self, source: MapTileSource) -> Result<&TileUpstream, String> {
        match source {
            MapTileSource::Vector => Ok(&self.vector),
            MapTileSource::Satellite { .. } => self
                .satellite
                .as_ref()
                .filter(|upstream| upstream.source == source)
                .ok_or_else(|| "This satellite map source is not configured".to_string()),
        }
    }

    pub(crate) fn usage(&self) -> Result<TileCacheUsage, String> {
        let accounting = self
            .maintenance
            .accounting
            .lock()
            .map_err(|error| error.to_string())?;
        Ok(TileCacheUsage {
            used_bytes: accounting.total_size,
            limit_bytes: accounting.limit,
            min_limit_bytes: MIN_TILE_CACHE_LIMIT,
            max_limit_bytes: MAX_TILE_CACHE_LIMIT,
            limit_step_bytes: TILE_CACHE_LIMIT_STEP,
        })
    }

    /// Applies a new limit and evicts least recently used tiles down to it.
    pub(crate) fn set_limit(&self, cache_limit: u64) -> Result<TileCacheUsage, String> {
        let cache_limit = validate_tile_cache_limit(cache_limit)?;
        self.maintenance
            .accounting
            .lock()
            .map_err(|error| error.to_string())?
            .limit = cache_limit;
        self.reconcile_and_evict()?;
        self.usage()
    }

    /// The tile at `coordinates` from `source`'s upstream or the cache. Concurrent requests for one
    /// tile of one source share a resolution.
    pub(crate) fn resolve(
        &self,
        source: MapTileSource,
        coordinates: TileCoordinates,
    ) -> Result<TilePayload, String> {
        let upstream = self.upstream(source)?;
        let key = (source, coordinates);
        let (in_flight, owns_resolution) = {
            let mut requests = self.in_flight.lock().map_err(|error| error.to_string())?;
            if let Some(in_flight) = requests.get(&key) {
                (Arc::clone(in_flight), false)
            } else {
                let in_flight = Arc::new(InFlightTile {
                    result: Mutex::new(None),
                    ready: Condvar::new(),
                });
                requests.insert(key, Arc::clone(&in_flight));
                (in_flight, true)
            }
        };

        if !owns_resolution {
            let mut result = in_flight.result.lock().map_err(|error| error.to_string())?;
            while result.is_none() {
                result = in_flight
                    .ready
                    .wait(result)
                    .map_err(|error| error.to_string())?;
            }
            return result.clone().expect("in-flight tile result is ready");
        }

        let result = self.resolve_owned(upstream, coordinates);
        {
            let mut shared_result = in_flight.result.lock().map_err(|error| error.to_string())?;
            *shared_result = Some(result.clone());
            in_flight.ready.notify_all();
        }
        self.in_flight
            .lock()
            .map_err(|error| error.to_string())?
            .remove(&key);
        result
    }

    fn resolve_owned(
        &self,
        upstream: &TileUpstream,
        coordinates: TileCoordinates,
    ) -> Result<TilePayload, String> {
        let access = self
            .maintenance
            .gate
            .read()
            .map_err(|error| error.to_string())?;
        let outcome = self.resolve_with_access(upstream, coordinates)?;
        drop(access);
        if outcome.persistent_write {
            self.evict_if_needed()?;
        }
        Ok(TilePayload {
            bytes: outcome.payload,
            cache_status: outcome.cache_status,
            content_type: outcome.content_type,
        })
    }

    fn resolve_with_access(
        &self,
        upstream: &TileUpstream,
        coordinates: TileCoordinates,
    ) -> Result<ResolveOutcome, String> {
        let paths = self.cache_paths(upstream, coordinates);
        let upstream_url = upstream
            .url_template
            .replace("{z}", &coordinates.zoom.to_string())
            .replace("{x}", &coordinates.x.to_string())
            .replace("{y}", &coordinates.y.to_string());
        let mut request = upstream.client.get(upstream_url).build().map_err(|error| {
            format!(
                "Failed to build tile upstream request: {}",
                error.without_url()
            )
        })?;
        let cached = self.read_cached(upstream, &paths, coordinates)?;

        if let Some(cached) = cached {
            let policy_request = cache_request(&request)?;
            match cached
                .metadata
                .policy
                .before_request(&policy_request, SystemTime::now())
            {
                BeforeRequest::Fresh(_) => {
                    touch(&paths.payload)?;
                    return Ok(ResolveOutcome {
                        content_type: served_content_type(cached.metadata.raster_format),
                        payload: cached.payload,
                        persistent_write: false,
                        cache_status: TileCacheStatus::Hit,
                    });
                }
                BeforeRequest::Stale {
                    request: conditional,
                    matches: true,
                } if upstream.source == MapTileSource::Vector => {
                    *request.headers_mut() = conditional.headers;
                    return self.fetch(upstream, request, Some(cached), &paths, coordinates);
                }
                // A stale raster tile is fetched again unconditionally. A tile cached for another
                // URL, when the satellite provider changed, is gone either way.
                BeforeRequest::Stale { .. } => {
                    self.remove_pair(&paths)?;
                }
            }
        }

        self.fetch(upstream, request, None, &paths, coordinates)
    }

    fn fetch(
        &self,
        upstream: &TileUpstream,
        request: reqwest::blocking::Request,
        cached: Option<CachedTile>,
        paths: &CachePaths,
        coordinates: TileCoordinates,
    ) -> Result<ResolveOutcome, String> {
        let policy_request = cache_request(&request)?;
        let response = match upstream.client.execute(request) {
            Ok(response) => response,
            Err(error) => {
                let error = error.without_url();
                return self.cached_fallback(cached, paths, || {
                    format!("Tile upstream request failed: {error}")
                });
            }
        };
        let response_time = SystemTime::now();
        let mut policy_response = cache_response(&response)?;
        if matches!(upstream.source, MapTileSource::Satellite { .. }) {
            canonicalize_cache_control(policy_response.headers_mut());
        }

        // Raster requests are never conditional, so a 304 to one has no cached tile either.
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            let Some(cached) = cached else {
                return Err("Tile upstream returned 304 without a cached tile".to_string());
            };
            let content_type = served_content_type(cached.metadata.raster_format);
            return match cached.metadata.policy.after_response(
                &policy_request,
                &policy_response,
                response_time,
            ) {
                AfterResponse::NotModified(policy, _) if policy.is_storable() => {
                    let metadata = self.metadata(
                        upstream,
                        coordinates,
                        cached.payload.len(),
                        policy,
                        cached.metadata.raster_format,
                    );
                    self.persist(paths, &metadata, CacheWrite::MetadataOnly)?;
                    touch(&paths.payload)?;
                    Ok(ResolveOutcome {
                        payload: cached.payload,
                        persistent_write: true,
                        cache_status: TileCacheStatus::Revalidated,
                        content_type,
                    })
                }
                _ => {
                    touch(&paths.payload)?;
                    Ok(ResolveOutcome {
                        payload: cached.payload,
                        persistent_write: false,
                        cache_status: TileCacheStatus::Revalidated,
                        content_type,
                    })
                }
            };
        }

        let raster_format = match upstream.source {
            MapTileSource::Vector => None,
            MapTileSource::Satellite { .. } => RasterFormat::from_content_type(response.headers()),
        };
        let media_type_matches = match upstream.source {
            MapTileSource::Vector => is_vector_tile_response(response.headers()),
            MapTileSource::Satellite { .. } => raster_format.is_some(),
        };
        if response.status() != reqwest::StatusCode::OK || !media_type_matches {
            return self.cached_fallback(cached, paths, || {
                format!(
                    "Tile upstream returned invalid HTTP response {}",
                    response.status().as_u16()
                )
            });
        }

        let cache_status = if cached.is_some() {
            TileCacheStatus::Refreshed
        } else {
            TileCacheStatus::Miss
        };
        let policy = if let Some(cached) = cached.as_ref() {
            match cached.metadata.policy.after_response(
                &policy_request,
                &policy_response,
                response_time,
            ) {
                AfterResponse::Modified(policy, _) | AfterResponse::NotModified(policy, _) => {
                    policy
                }
            }
        } else {
            CachePolicy::new(&policy_request, &policy_response)
        };
        let payload = match (upstream.source, raster_format) {
            (MapTileSource::Satellite { tile_size, .. }, Some(format)) => {
                read_raster_tile(response, format, tile_size)
            }
            _ => response
                .bytes()
                .map(|payload| payload.to_vec())
                .map_err(|error| {
                    format!(
                        "Failed to read tile upstream response: {}",
                        error.without_url()
                    )
                }),
        };
        let payload = match payload {
            Ok(payload) => payload,
            Err(error) => return self.cached_fallback(cached, paths, || error),
        };

        let mut persistent_write = false;
        if policy.is_storable() {
            let metadata =
                self.metadata(upstream, coordinates, payload.len(), policy, raster_format);
            self.persist(paths, &metadata, CacheWrite::PayloadAndMetadata(&payload))?;
            persistent_write = true;
        }
        Ok(ResolveOutcome {
            payload,
            persistent_write,
            cache_status,
            content_type: served_content_type(raster_format),
        })
    }

    /// The stale cached tile when the upstream failed, otherwise `error`. Only vector tiles get here
    /// with one.
    fn cached_fallback<F>(
        &self,
        cached: Option<CachedTile>,
        paths: &CachePaths,
        error: F,
    ) -> Result<ResolveOutcome, String>
    where
        F: FnOnce() -> String,
    {
        if let Some(cached) = cached {
            touch(&paths.payload)?;
            Ok(ResolveOutcome {
                content_type: served_content_type(cached.metadata.raster_format),
                payload: cached.payload,
                persistent_write: false,
                cache_status: TileCacheStatus::Stale,
            })
        } else {
            Err(error())
        }
    }

    fn metadata(
        &self,
        upstream: &TileUpstream,
        coordinates: TileCoordinates,
        content_length: usize,
        policy: CachePolicy,
        raster_format: Option<RasterFormat>,
    ) -> CachedTileMetadata {
        CachedTileMetadata {
            version: 2,
            cache_namespace: upstream.cache_namespace.clone(),
            zoom: coordinates.zoom,
            x: coordinates.x,
            y: coordinates.y,
            content_length,
            policy,
            raster_format,
        }
    }

    fn cache_paths(&self, upstream: &TileUpstream, coordinates: TileCoordinates) -> CachePaths {
        let directory = self
            .cache_root
            .join(&upstream.cache_namespace)
            .join(coordinates.zoom.to_string())
            .join(coordinates.x.to_string());
        let extension = upstream.payload_extension();
        let payload = directory.join(format!("{}.{extension}", coordinates.y));
        let metadata = directory.join(format!("{}.{extension}.json", coordinates.y));
        CachePaths {
            directory,
            payload,
            metadata,
        }
    }

    fn read_cached(
        &self,
        upstream: &TileUpstream,
        paths: &CachePaths,
        coordinates: TileCoordinates,
    ) -> Result<Option<CachedTile>, String> {
        let payload_exists = paths.payload.try_exists().map_err(|error| {
            format!(
                "Failed to inspect tile cache {}: {error}",
                paths.payload.display()
            )
        })?;
        let metadata_exists = paths.metadata.try_exists().map_err(|error| {
            format!(
                "Failed to inspect tile cache {}: {error}",
                paths.metadata.display()
            )
        })?;
        if !payload_exists && !metadata_exists {
            return Ok(None);
        }

        let cached = fs::read(&paths.payload)
            .ok()
            .zip(fs::read(&paths.metadata).ok())
            .and_then(|(payload, metadata)| {
                let metadata = serde_json::from_slice::<CachedTileMetadata>(&metadata).ok()?;
                valid_cached_payload(upstream, &payload, &metadata, coordinates)
                    .then_some(CachedTile { payload, metadata })
            });
        if cached.is_none() {
            self.remove_pair(paths)?;
        }
        Ok(cached)
    }

    fn persist(
        &self,
        paths: &CachePaths,
        metadata: &CachedTileMetadata,
        write: CacheWrite<'_>,
    ) -> Result<(), String> {
        let mut accounting = self
            .maintenance
            .accounting
            .lock()
            .map_err(|error| error.to_string())?;
        if matches!(write, CacheWrite::PayloadAndMetadata(_)) {
            fs::create_dir_all(&paths.directory).map_err(|error| {
                format!(
                    "Failed to create tile cache directory {}: {error}",
                    paths.directory.display()
                )
            })?;
        }
        let transaction_id = Uuid::new_v4();
        let temporary = CacheTemporaryPaths {
            payload: paths.directory.join(format!(".{transaction_id}.pbf.tmp")),
            metadata: paths.directory.join(format!(".{transaction_id}.json.tmp")),
        };
        let metadata_bytes = serde_json::to_vec(metadata)
            .map_err(|error| format!("Failed to serialize tile cache metadata: {error}"))?;
        let result = write_cache_entry(paths, &temporary, &metadata_bytes, write);
        let _ = fs::remove_file(temporary.payload);
        let _ = fs::remove_file(temporary.metadata);
        if result.is_err() {
            let _ = remove_if_present(&paths.metadata);
            let _ = remove_if_present(&paths.payload);
        }
        let current_size = if result.is_ok() {
            cache_pair_size(paths)?
        } else {
            0
        };
        replace_accounted_entry(&mut accounting, &paths.payload, current_size);
        result
    }

    fn remove_pair(&self, paths: &CachePaths) -> Result<(), String> {
        let mut accounting = self
            .maintenance
            .accounting
            .lock()
            .map_err(|error| error.to_string())?;
        remove_if_present(&paths.metadata)?;
        remove_if_present(&paths.payload)?;
        replace_accounted_entry(&mut accounting, &paths.payload, 0);
        Ok(())
    }

    fn initialize_cache(&self) -> Result<(), String> {
        self.reconcile_and_evict()
    }

    fn evict_if_needed(&self) -> Result<(), String> {
        let over_limit = {
            let accounting = self
                .maintenance
                .accounting
                .lock()
                .map_err(|error| error.to_string())?;
            accounting.total_size > accounting.limit
        };
        if over_limit {
            self.reconcile_and_evict()?;
        }
        Ok(())
    }

    fn reconcile_and_evict(&self) -> Result<(), String> {
        let _maintenance = self
            .maintenance
            .gate
            .write()
            .map_err(|error| error.to_string())?;
        let mut entries = scan_persistent_entries(&self.cache_root)?;
        entries.sort_by_key(|entry| entry.modified);

        let mut accounting = self
            .maintenance
            .accounting
            .lock()
            .map_err(|error| error.to_string())?;
        let mut total_size = entries
            .iter()
            .fold(0_u64, |total, entry| total.saturating_add(entry.size));
        let mut retained_entries = HashMap::new();
        for entry in entries {
            if total_size > accounting.limit {
                remove_if_present(&entry.paths.metadata)?;
                remove_if_present(&entry.paths.payload)?;
                total_size = total_size.saturating_sub(entry.size);
            } else {
                retained_entries.insert(entry.paths.payload, entry.size);
            }
        }
        accounting.total_size = total_size;
        accounting.entries = retained_entries;
        Ok(())
    }

    pub(crate) fn clear(&self) -> Result<(), String> {
        let _maintenance = self
            .maintenance
            .gate
            .write()
            .map_err(|error| error.to_string())?;
        match fs::remove_dir_all(&self.cache_root) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "Failed to clear tile cache {}: {error}",
                    self.cache_root.display()
                ));
            }
        }
        let mut accounting = self
            .maintenance
            .accounting
            .lock()
            .map_err(|error| error.to_string())?;
        accounting.total_size = 0;
        accounting.entries.clear();
        Ok(())
    }
}

struct CachePaths {
    directory: PathBuf,
    payload: PathBuf,
    metadata: PathBuf,
}

struct CacheTemporaryPaths {
    payload: PathBuf,
    metadata: PathBuf,
}

#[derive(Clone, Copy)]
enum CacheWrite<'a> {
    PayloadAndMetadata(&'a [u8]),
    MetadataOnly,
}

fn write_cache_entry(
    paths: &CachePaths,
    temporary: &CacheTemporaryPaths,
    metadata: &[u8],
    write: CacheWrite<'_>,
) -> Result<(), String> {
    if let CacheWrite::PayloadAndMetadata(payload) = write {
        write_synced(&temporary.payload, payload)?;
    }
    write_synced(&temporary.metadata, metadata)?;
    remove_if_present(&paths.metadata)?;
    if matches!(write, CacheWrite::PayloadAndMetadata(_)) {
        remove_if_present(&paths.payload)?;
        fs::rename(&temporary.payload, &paths.payload)
            .map_err(|error| format!("Failed to promote tile payload into cache: {error}"))?;
    }
    fs::rename(&temporary.metadata, &paths.metadata)
        .map_err(|error| format!("Failed to promote tile metadata into cache: {error}"))
}

fn scan_persistent_entries(cache_root: &Path) -> Result<Vec<PersistentEntry>, String> {
    if !cache_root.try_exists().map_err(|error| {
        format!(
            "Failed to inspect tile cache root {}: {error}",
            cache_root.display()
        )
    })? {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    collect_cache_files(cache_root, &mut files)?;
    let mut valid_files = HashSet::new();
    let mut entries = Vec::new();
    for payload in files.iter().filter(|path| {
        path.extension().is_some_and(|extension| {
            extension == VECTOR_PAYLOAD_EXTENSION || extension == RASTER_PAYLOAD_EXTENSION
        })
    }) {
        if let Some(entry) = inspect_persistent_entry(cache_root, payload)? {
            valid_files.insert(entry.paths.payload.clone());
            valid_files.insert(entry.paths.metadata.clone());
            entries.push(entry);
        }
    }

    // Everything else goes, the styles earlier versions cached here included.
    for artifact in files {
        if !valid_files.contains(&artifact) {
            remove_if_present(&artifact)?;
        }
    }
    Ok(entries)
}

fn collect_cache_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(directory).map_err(|error| {
        format!(
            "Failed to read tile cache directory {}: {error}",
            directory.display()
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "Failed to inspect tile cache directory {}: {error}",
                directory.display()
            )
        })?;
        let file_type = entry.file_type().map_err(|error| {
            format!(
                "Failed to inspect tile cache artifact {}: {error}",
                entry.path().display()
            )
        })?;
        if file_type.is_dir() {
            collect_cache_files(&entry.path(), files)?;
        } else {
            files.push(entry.path());
        }
    }
    Ok(())
}

fn inspect_persistent_entry(
    cache_root: &Path,
    payload_path: &Path,
) -> Result<Option<PersistentEntry>, String> {
    let relative = payload_path.strip_prefix(cache_root).map_err(|error| {
        format!(
            "Tile cache entry {} is outside cache root: {error}",
            payload_path.display()
        )
    })?;
    let components = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => value.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>();
    if components.len() != 4 {
        return Ok(None);
    }
    // The extension tells a raster tile from a vector one, and how deep its zoom may go.
    let (extension, raster, max_zoom) = match payload_path.extension().and_then(|e| e.to_str()) {
        Some(VECTOR_PAYLOAD_EXTENSION) => (VECTOR_PAYLOAD_EXTENSION, false, VECTOR_MAX_ZOOM),
        Some(RASTER_PAYLOAD_EXTENSION) => (RASTER_PAYLOAD_EXTENSION, true, MAX_TILE_ZOOM),
        _ => return Ok(None),
    };
    let namespace = components[0];
    let Some(zoom) = parse_decimal(components[1]).and_then(|value| u8::try_from(value).ok()) else {
        return Ok(None);
    };
    let Some(x) = parse_decimal(components[2]) else {
        return Ok(None);
    };
    let Some(y) = components[3]
        .strip_suffix(&format!(".{extension}"))
        .and_then(parse_decimal)
    else {
        return Ok(None);
    };
    if namespace.is_empty()
        || !namespace
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        || zoom > max_zoom
    {
        return Ok(None);
    }
    let coordinate_limit = 1_u32 << zoom;
    if x >= coordinate_limit || y >= coordinate_limit {
        return Ok(None);
    }

    let metadata_path = payload_path.with_extension(format!("{extension}.json"));
    let payload_file = fs::metadata(payload_path).map_err(|error| {
        format!(
            "Failed to inspect cached tile payload {}: {error}",
            payload_path.display()
        )
    })?;
    let metadata = match fs::read(&metadata_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<CachedTileMetadata>(&bytes).ok())
    {
        Some(metadata) => metadata,
        None => return Ok(None),
    };
    if metadata.version != 2
        || metadata.cache_namespace != namespace
        || metadata.zoom != zoom
        || metadata.x != x
        || metadata.y != y
        || metadata.content_length as u64 != payload_file.len()
        || !metadata.policy.is_storable()
        || metadata.raster_format.is_some() != raster
    {
        return Ok(None);
    }

    let metadata_file = fs::metadata(&metadata_path).map_err(|error| {
        format!(
            "Failed to inspect cached tile metadata {}: {error}",
            metadata_path.display()
        )
    })?;
    Ok(Some(PersistentEntry {
        paths: CachePaths {
            directory: payload_path
                .parent()
                .expect("validated cache payload has a parent")
                .to_path_buf(),
            payload: payload_path.to_path_buf(),
            metadata: metadata_path,
        },
        size: payload_file.len() + metadata_file.len(),
        modified: payload_file.modified().map_err(|error| {
            format!(
                "Failed to read cached tile access time {}: {error}",
                payload_path.display()
            )
        })?,
    }))
}

fn cache_pair_size(paths: &CachePaths) -> Result<u64, String> {
    Ok(file_size_if_present(&paths.payload)? + file_size_if_present(&paths.metadata)?)
}

fn file_size_if_present(path: &Path) -> Result<u64, String> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(format!(
            "Failed to inspect tile cache file {}: {error}",
            path.display()
        )),
    }
}

fn replace_accounted_entry(accounting: &mut CacheAccounting, payload: &Path, current_size: u64) {
    if let Some(previous_size) = accounting.entries.remove(payload) {
        accounting.total_size = accounting.total_size.saturating_sub(previous_size);
    }
    if current_size > 0 {
        accounting
            .entries
            .insert(payload.to_path_buf(), current_size);
        accounting.total_size = accounting.total_size.saturating_add(current_size);
    }
}

fn touch(path: &Path) -> Result<(), String> {
    fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(SystemTime::now()))
        .map_err(|error| {
            format!(
                "Failed to update cached tile access time {}: {error}",
                path.display()
            )
        })
}

fn valid_cached_payload(
    upstream: &TileUpstream,
    payload: &[u8],
    metadata: &CachedTileMetadata,
    coordinates: TileCoordinates,
) -> bool {
    metadata.version == 2
        && metadata.cache_namespace == upstream.cache_namespace
        && metadata.zoom == coordinates.zoom
        && metadata.x == coordinates.x
        && metadata.y == coordinates.y
        && metadata.content_length == payload.len()
        && metadata.policy.is_storable()
        && metadata.raster_format.is_some()
            == matches!(upstream.source, MapTileSource::Satellite { .. })
}

/// A raster tile's bytes once they are no larger than [`MAX_RASTER_TILE_BYTES`], start like the
/// `format` the response declared, and decode to a `tile_size` square. Errors leave the URL out.
fn read_raster_tile(
    response: reqwest::blocking::Response,
    format: RasterFormat,
    tile_size: u16,
) -> Result<Vec<u8>, String> {
    let too_large =
        || format!("Raster tile upstream response is larger than {MAX_RASTER_TILE_BYTES} bytes");
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RASTER_TILE_BYTES)
    {
        return Err(too_large());
    }
    let mut payload = Vec::new();
    response
        .take(MAX_RASTER_TILE_BYTES + 1)
        .read_to_end(&mut payload)
        .map_err(|error| {
            format!(
                "Failed to read raster tile upstream response: {}",
                error.kind()
            )
        })?;
    if payload.len() as u64 > MAX_RASTER_TILE_BYTES {
        return Err(too_large());
    }
    if !payload.starts_with(format.signature()) {
        return Err(format!(
            "Raster tile upstream response is not the {} it declares",
            format.content_type()
        ));
    }
    ovrley_map::gpu::decode_raster_tile(&payload, tile_size)
        .map_err(|error| format!("Raster tile upstream response does not decode: {error}"))?;
    Ok(payload)
}

/// Rewrites `Cache-Control` as one header with lowercase directive names, which the cache policy
/// matches case-sensitively. A value it can't split safely (not visible ASCII, a quoted argument, or
/// a name or argument that isn't a token) becomes `no-store`.
fn canonicalize_cache_control(headers: &mut HeaderMap) {
    if !headers.contains_key(CACHE_CONTROL) {
        return;
    }
    let canonical = headers
        .get_all(CACHE_CONTROL)
        .iter()
        .map(|value| value.to_str().ok())
        .collect::<Option<Vec<_>>>()
        .and_then(|values| {
            values
                .iter()
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|directive| !directive.is_empty())
                .map(canonical_cache_directive)
                .collect::<Option<Vec<_>>>()
        })
        .map_or_else(|| "no-store".to_string(), |directives| directives.join(", "));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_str(&canonical).expect("canonical Cache-Control is visible ASCII"),
    );
}

fn canonical_cache_directive(directive: &str) -> Option<String> {
    let is_token = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    };
    let (name, argument) = match directive.split_once('=') {
        Some((name, argument)) => (name.trim(), Some(argument.trim())),
        None => (directive, None),
    };
    if !is_token(name) || argument.is_some_and(|argument| !is_token(argument)) {
        return None;
    }
    let name = name.to_ascii_lowercase();
    Some(match argument {
        Some(argument) => format!("{name}={argument}"),
        None => name,
    })
}

fn is_vector_tile_response(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| {
            matches!(
                media_type.trim().to_ascii_lowercase().as_str(),
                "application/x-protobuf"
                    | "application/vnd.mapbox-vector-tile"
                    | "application/octet-stream"
            )
        })
}

fn cache_request(request: &reqwest::blocking::Request) -> Result<http::Request<()>, String> {
    let mut cache_request = http::Request::builder()
        .method(request.method().clone())
        .uri(request.url().as_str())
        .body(())
        .map_err(|error| format!("Failed to build cache-policy request: {error}"))?;
    *cache_request.headers_mut() = request.headers().clone();
    Ok(cache_request)
}

fn cache_response(response: &reqwest::blocking::Response) -> Result<http::Response<()>, String> {
    let mut cache_response = http::Response::builder()
        .status(response.status())
        .body(())
        .map_err(|error| format!("Failed to build cache-policy response: {error}"))?;
    *cache_response.headers_mut() = response.headers().clone();
    Ok(cache_response)
}

fn write_synced(path: &Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write;

    let mut file = fs::File::create(path).map_err(|error| {
        format!(
            "Failed to create tile cache file {}: {error}",
            path.display()
        )
    })?;
    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .map_err(|error| {
            format!(
                "Failed to write tile cache file {}: {error}",
                path.display()
            )
        })
}

fn remove_if_present(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Failed to remove invalid tile cache file {}: {error}",
            path.display()
        )),
    }
}

/// A vector tile route: `/tiles/{z}/{x}/{y}.pbf`.
pub(crate) fn parse_tile_path(path: &str) -> Option<TileCoordinates> {
    let (zoom, x, y) = parse_tile_route(path.strip_prefix("/tiles/")?, ".pbf")?;
    TileCoordinates::for_source(MapTileSource::Vector, zoom, x, y)
}

/// A satellite tile route: `/satellite-tiles/{z}/{x}/{y}`, within `satellite`'s zooms.
pub(crate) fn parse_satellite_tile_path(
    path: &str,
    satellite: MapTileSource,
) -> Option<TileCoordinates> {
    let (zoom, x, y) = parse_tile_route(path.strip_prefix("/satellite-tiles/")?, "")?;
    TileCoordinates::for_source(satellite, zoom, x, y)
}

fn parse_tile_route(route: &str, suffix: &str) -> Option<(u32, u32, u32)> {
    let mut segments = route.split('/');
    let zoom = parse_decimal(segments.next()?)?;
    let x = parse_decimal(segments.next()?)?;
    let y = parse_decimal(segments.next()?.strip_suffix(suffix)?)?;
    segments.next().is_none().then_some((zoom, x, y))
}

fn parse_decimal(value: &str) -> Option<u32> {
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}
