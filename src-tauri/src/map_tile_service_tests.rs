//! Map style, vector tile and satellite tile route integration tests.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, SystemTime};

use uuid::Uuid;

use crate::map_styles::{MapData, MapStyleDirs, MapStyleRegistry};
use ovrley_map::gpu::labels::GlyphService;
use crate::map_tile_service::{MapTileService, TileCoordinates, DEFAULT_TILE_CACHE_LIMIT};
use ovrley_map::MapTileSource;
use crate::video_server::VideoServerHandle;

#[test]
fn rejects_invalid_tile_requests_before_cache_or_upstream_access() {
    let fake_upstream = FakeUpstream::start();
    let cache_root = temp_cache_root("invalid-routes");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");

    for path in [
        "/tiles/20/0/0.pbf",
        "/tiles/1/2/0.pbf",
        "/tiles/1/0/2.pbf",
        "/tiles/-1/0/0.pbf",
        "/tiles/1/+0/0.pbf",
        "/tiles/1/0/0.jpg",
        "/tiles/1/0/0.pbf/extra",
    ] {
        let response = request(port, "GET", path);
        assert!(
            response_headers(&response).starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for {path}"
        );
    }

    let unsupported_method = request(port, "POST", "/tiles/1/0/0.pbf");
    assert!(response_headers(&unsupported_method).starts_with("HTTP/1.1 405 Method Not Allowed"));

    let unrelated = request(port, "GET", "/not-a-tile");
    assert!(response_headers(&unrelated).starts_with("HTTP/1.1 404 Not Found"));
    assert!(fake_upstream.requests().is_empty());
    assert!(!cache_root.exists());
}

#[test]
fn serves_installed_styles_with_their_tiles_from_this_server() {
    let fake_upstream = FakeUpstream::start();
    let cache_root = temp_cache_root("styles");
    let tiles = MapTileService::new(
        cache_root.clone(),
        format!("http://127.0.0.1:{}/{{z}}/{{x}}/{{y}}.pbf", fake_upstream.port),
        "openfreemap-planet".to_string(),
    )
    .expect("tile service");
    let server = VideoServerHandle::new();
    server
        .start_with_map_data(MapData::new(installed_styles(), tiles, glyph_service()))
        .expect("server starts");
    let port = server.port().expect("server port");

    let liberty = request(port, "GET", "/styles/liberty");
    assert!(response_headers(&liberty).contains("Content-Type: application/json"));
    assert!(response_headers(&liberty).contains("Access-Control-Allow-Origin: *"));
    assert!(!response_headers(&liberty).contains("X-OVRLEY-Cache"));
    let served: serde_json::Value = serde_json::from_slice(response_body(&liberty)).expect("served style");
    assert_eq!(
        served["sources"]["openmaptiles"]["tiles"][0],
        format!("http://127.0.0.1:{port}/tiles/{{z}}/{{x}}/{{y}}.pbf")
    );
    assert!(served["sources"]["openmaptiles"].get("url").is_none());

    let unknown = request(port, "GET", "/styles/unknown");
    assert!(response_headers(&unknown).starts_with("HTTP/1.1 404 Not Found"));
    let unsupported_method = request(port, "POST", "/styles/liberty");
    assert!(response_headers(&unsupported_method).starts_with("HTTP/1.1 405 Method Not Allowed"));
    assert!(fake_upstream.requests().is_empty());
}

#[test]
fn fetches_persists_and_reuses_a_vector_tile() {
    let tile_bytes = b"\x89PBF\r\n\x1a\nOVRLEY tile fixture";
    let fake_upstream = FakeUpstream::start();
    let cache_root = temp_cache_root("cache-miss-hit");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");

    let first = request(port, "GET", "/tiles/2/1/3.pbf");
    let first_headers = response_headers(&first);
    assert!(first_headers.starts_with("HTTP/1.1 200 OK"));
    assert!(first_headers.contains("Content-Type: application/vnd.mapbox-vector-tile"));
    assert!(first_headers.contains("Access-Control-Allow-Origin: *"));
    assert!(first_headers.contains("Cache-Control: no-store"));
    assert!(first_headers.contains("X-OVRLEY-Cache: miss"));
    assert_eq!(response_body(&first), tile_bytes);

    let requests = fake_upstream.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("GET /2/1/3.pbf\n"));
    let request_headers = requests[0].to_ascii_lowercase();
    assert!(request_headers.contains(&format!(
        "user-agent: ovrley/{} (+https://www.ovrley.cc)",
        env!("CARGO_PKG_VERSION")
    )));
    assert!(!request_headers.contains("cache-control:"));
    assert!(!request_headers.contains("pragma:"));

    let payload_path = cache_root.join("openfreemap-planet/2/1/3.pbf");
    let metadata_path = cache_root.join("openfreemap-planet/2/1/3.pbf.json");
    assert_eq!(
        std::fs::read(&payload_path).expect("cached payload"),
        tile_bytes
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&metadata_path).expect("cached metadata"))
            .expect("valid metadata JSON");
    assert_eq!(metadata["version"], 2);
    assert_eq!(metadata["contentLength"], tile_bytes.len());
    assert!(metadata["policy"].is_object());
    assert!(
        std::fs::read_dir(payload_path.parent().expect("payload directory"))
            .expect("cache directory")
            .all(|entry| !entry
                .expect("cache entry")
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp"))
    );

    let second = request(port, "GET", "/tiles/2/1/3.pbf");
    assert!(response_headers(&second).contains("X-OVRLEY-Cache: hit"));
    assert_eq!(response_body(&second), tile_bytes);
    assert_eq!(fake_upstream.requests().len(), 1);

    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn incomplete_and_malformed_cache_pairs_are_refetched() {
    let tile_bytes = b"\x89PBF\r\n\x1a\nOVRLEY tile fixture";
    let fake_upstream = FakeUpstream::start();
    let cache_root = temp_cache_root("invalid-pairs");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");
    let payload_path = cache_root.join("openfreemap-planet/2/1/3.pbf");
    let metadata_path = cache_root.join("openfreemap-planet/2/1/3.pbf.json");

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile_bytes
    );

    std::fs::remove_file(&metadata_path).expect("remove metadata");
    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile_bytes
    );

    std::fs::remove_file(&payload_path).expect("remove payload");
    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile_bytes
    );

    std::fs::write(&metadata_path, b"not JSON").expect("corrupt metadata");
    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile_bytes
    );

    assert_eq!(fake_upstream.requests().len(), 4);
    assert_eq!(
        std::fs::read(payload_path).expect("repaired payload"),
        tile_bytes
    );
    serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(metadata_path).expect("repaired metadata"),
    )
    .expect("repaired metadata JSON");
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn stale_tile_is_conditionally_revalidated_and_304_refreshes_metadata() {
    let tile_bytes = b"\x89PBF\r\n\x1a\nold tile";
    let fake_upstream = FakeUpstream::start_with(vec![
        FakeResponse::pbf(tile_bytes, "public, max-age=0").with_header("ETag", "\"tile-v1\""),
        FakeResponse::empty(304)
            .with_header("Cache-Control", "public, max-age=3600")
            .with_header("ETag", "\"tile-v1\""),
    ]);
    let cache_root = temp_cache_root("revalidate-304");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");
    let metadata_path = cache_root.join("openfreemap-planet/2/1/3.pbf.json");

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile_bytes
    );
    let metadata_before = std::fs::read(&metadata_path).expect("initial metadata");

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile_bytes
    );
    let metadata_after = std::fs::read(&metadata_path).expect("revalidated metadata");
    assert_ne!(metadata_after, metadata_before);

    let upstream_requests = fake_upstream.requests();
    assert_eq!(upstream_requests.len(), 2);
    assert!(upstream_requests[1]
        .to_ascii_lowercase()
        .contains("if-none-match: \"tile-v1\""));

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile_bytes
    );
    assert_eq!(fake_upstream.requests().len(), 2);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn changed_revalidation_replaces_payload_and_policy() {
    let old_tile = b"\x89PBF\r\n\x1a\nold tile";
    let new_tile = b"\x89PBF\r\n\x1a\nnew tile";
    let fake_upstream = FakeUpstream::start_with(vec![
        FakeResponse::pbf(old_tile, "public, max-age=0").with_header("ETag", "\"tile-v1\""),
        FakeResponse::pbf(new_tile, "public, max-age=3600").with_header("ETag", "\"tile-v2\""),
    ]);
    let cache_root = temp_cache_root("revalidate-changed");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");
    let payload_path = cache_root.join("openfreemap-planet/2/1/3.pbf");
    let metadata_path = cache_root.join("openfreemap-planet/2/1/3.pbf.json");

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        old_tile
    );
    let old_metadata = std::fs::read(&metadata_path).expect("old metadata");

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        new_tile
    );
    assert_eq!(std::fs::read(&payload_path).expect("new payload"), new_tile);
    assert_ne!(
        std::fs::read(&metadata_path).expect("new metadata"),
        old_metadata
    );

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        new_tile
    );
    assert_eq!(fake_upstream.requests().len(), 2);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn non_storable_response_is_returned_without_persistence() {
    let tile = b"\x89PBF\r\n\x1a\nprivate tile";
    let fake_upstream = FakeUpstream::start_with(vec![
        FakeResponse::pbf(tile, "no-store"),
        FakeResponse::pbf(tile, "no-store"),
    ]);
    let cache_root = temp_cache_root("no-store");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile
    );
    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile
    );
    assert_eq!(fake_upstream.requests().len(), 2);
    assert!(!cache_root.join("openfreemap-planet/2/1/3.pbf").exists());
    assert!(!cache_root
        .join("openfreemap-planet/2/1/3.pbf.json")
        .exists());
}

#[test]
fn stale_tile_survives_upstream_failures_without_metadata_changes() {
    let tile = b"\x89PBF\r\n\x1a\nstale tile";
    let fake_upstream = FakeUpstream::start_with(vec![
        FakeResponse::pbf(tile, "public, max-age=0").with_header("ETag", "\"tile-v1\""),
        FakeResponse::empty(500),
        FakeResponse::text("not a PBF"),
        FakeResponse::disconnect(),
        FakeResponse::pbf(b"\x89PBF\r\n\x1a\ntoo late", "public, max-age=3600")
            .with_delay(Duration::from_millis(400)),
    ]);
    let cache_root = temp_cache_root("stale-on-error");
    let server = tile_server_with_timeouts(&cache_root, &fake_upstream, Duration::from_millis(100));
    let port = server.port().expect("server port");
    let metadata_path = cache_root.join("openfreemap-planet/2/1/3.pbf.json");

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile
    );
    let original_metadata = std::fs::read(&metadata_path).expect("initial metadata");

    for _ in 0..4 {
        assert_eq!(
            response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
            tile
        );
        assert_eq!(
            std::fs::read(&metadata_path).expect("unchanged metadata"),
            original_metadata
        );
    }

    assert_eq!(fake_upstream.requests().len(), 5);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn uncached_upstream_failure_returns_bad_gateway() {
    let fake_upstream = FakeUpstream::start_with(vec![FakeResponse::empty(503)]);
    let cache_root = temp_cache_root("uncached-error");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");

    let response = request(port, "GET", "/tiles/2/1/3.pbf");
    assert!(response_headers(&response).starts_with("HTTP/1.1 502 Bad Gateway"));
    assert!(!cache_root.join("openfreemap-planet/2/1/3.pbf").exists());
    assert!(!cache_root
        .join("openfreemap-planet/2/1/3.pbf.json")
        .exists());
}

#[test]
fn concurrent_same_tile_requests_share_one_upstream_fetch() {
    let tile = b"\x89PBF\r\n\x1a\nshared tile";
    let fake_upstream =
        FakeUpstream::start_with(vec![
            FakeResponse::pbf(tile, "public, max-age=3600").with_delay(Duration::from_millis(200))
        ]);
    let cache_root = temp_cache_root("same-tile-dedup");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");

    let responses = concurrent_requests(port, vec!["/tiles/2/1/3.pbf"; 4]);
    assert!(responses
        .iter()
        .all(|response| response_body(response) == tile));
    assert_eq!(fake_upstream.requests().len(), 1);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn different_tiles_fetch_concurrently() {
    let fake_upstream = FakeUpstream::start_with(vec![
        FakeResponse::default_pbf().with_delay(Duration::from_millis(200)),
        FakeResponse::default_pbf().with_delay(Duration::from_millis(200)),
    ]);
    let cache_root = temp_cache_root("different-tile-concurrency");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");

    let responses = concurrent_requests(port, vec!["/tiles/2/1/2.pbf", "/tiles/2/1/3.pbf"]);
    assert!(responses
        .iter()
        .all(|response| response_headers(response).starts_with("HTTP/1.1 200 OK")));
    assert_eq!(fake_upstream.requests().len(), 2);
    assert!(fake_upstream.max_active() >= 2);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn successful_write_evicts_globally_oldest_entry_and_retains_recently_served_tile() {
    let tile = b"\x89PBF\r\n\x1a\nLRU tile fixture";
    let fake_upstream = FakeUpstream::start_with(vec![
        FakeResponse::pbf(tile, "public, max-age=3600"),
        FakeResponse::pbf(tile, "public, max-age=3600"),
        FakeResponse::pbf(tile, "public, max-age=3600"),
        FakeResponse::pbf(tile, "public, max-age=3600"),
    ]);
    let cache_root = temp_cache_root("global-lru");
    let obsolete_service = MapTileService::new_with_cache_limit(
        cache_root.clone(),
        format!(
            "http://127.0.0.1:{}/{{z}}/{{x}}/{{y}}.pbf",
            fake_upstream.port
        ),
        "obsolete-openfreemap".to_string(),
        u64::MAX,
    )
    .expect("obsolete tile service");
    let obsolete_server = VideoServerHandle::new();
    obsolete_server
        .start_with_map_data(MapData::new(installed_styles(), obsolete_service, glyph_service()))
        .expect("obsolete server starts");
    let obsolete_port = obsolete_server.port().expect("obsolete server port");

    for path in ["/tiles/2/1/1.pbf", "/tiles/2/1/2.pbf", "/tiles/2/1/3.pbf"] {
        assert_eq!(response_body(&request(obsolete_port, "GET", path)), tile);
    }

    let first = cache_root.join("obsolete-openfreemap/2/1/1.pbf");
    let second = cache_root.join("obsolete-openfreemap/2/1/2.pbf");
    let third = cache_root.join("obsolete-openfreemap/2/1/3.pbf");
    std::fs::File::options()
        .write(true)
        .open(&first)
        .expect("open first tile")
        .set_modified(SystemTime::now() - Duration::from_secs(300))
        .expect("date first tile");
    std::fs::File::options()
        .write(true)
        .open(&second)
        .expect("open second tile")
        .set_modified(SystemTime::now() - Duration::from_secs(200))
        .expect("date second tile");
    std::fs::File::options()
        .write(true)
        .open(&third)
        .expect("open third tile")
        .set_modified(SystemTime::now() - Duration::from_secs(100))
        .expect("date third tile");

    let first_sidecar = first.with_extension("pbf.json");
    let first_metadata = std::fs::read(&first_sidecar).expect("first tile metadata");
    let first_metadata_modified = std::fs::metadata(&first_sidecar)
        .expect("first sidecar metadata")
        .modified()
        .expect("first sidecar modification time");
    assert_eq!(
        response_body(&request(obsolete_port, "GET", "/tiles/2/1/1.pbf")),
        tile
    );
    assert_eq!(
        std::fs::read(&first_sidecar).expect("untouched first tile metadata"),
        first_metadata
    );
    assert_eq!(
        std::fs::metadata(&first_sidecar)
            .expect("untouched first sidecar metadata")
            .modified()
            .expect("untouched first sidecar modification time"),
        first_metadata_modified
    );
    let cache_limit = cache_pair_size(&first) + cache_pair_size(&second) + cache_pair_size(&third);
    drop(obsolete_server);

    let interrupted = cache_root.join("obsolete-openfreemap/4/5/.interrupted.pbf.tmp");
    let orphan = cache_root.join("obsolete-openfreemap/4/5/6.pbf.json");
    std::fs::create_dir_all(interrupted.parent().expect("artifact parent"))
        .expect("create artifact directory");
    std::fs::write(&interrupted, b"partial payload").expect("write interrupted payload");
    std::fs::write(&orphan, b"orphan sidecar").expect("write orphan sidecar");

    let active_service = MapTileService::new_with_cache_limit(
        cache_root.clone(),
        format!(
            "http://127.0.0.1:{}/{{z}}/{{x}}/{{y}}.pbf",
            fake_upstream.port
        ),
        "openfreemap-planet".to_string(),
        cache_limit,
    )
    .expect("active tile service");
    assert!(!interrupted.exists());
    assert!(!orphan.exists());
    let active_server = VideoServerHandle::new();
    active_server
        .start_with_map_data(MapData::new(installed_styles(), active_service, glyph_service()))
        .expect("active server starts");
    let active_port = active_server.port().expect("active server port");

    assert_eq!(
        response_body(&request(active_port, "GET", "/tiles/2/1/0.pbf")),
        tile
    );

    assert!(first.exists(), "recently served tile must be retained");
    assert!(!second.exists(), "globally oldest tile must be evicted");
    assert!(!cache_root
        .join("obsolete-openfreemap/2/1/2.pbf.json")
        .exists());
    assert!(third.exists());
    assert!(cache_root.join("openfreemap-planet/2/1/0.pbf").exists());
    assert_eq!(fake_upstream.requests().len(), 4);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn clear_removes_all_namespaces_and_a_later_request_repopulates_the_cache() {
    let tile = b"\x89PBF\r\n\x1a\nclear tile";
    let fake_upstream = FakeUpstream::start_with(vec![
        FakeResponse::pbf(tile, "public, max-age=3600"),
        FakeResponse::pbf(tile, "public, max-age=3600"),
    ]);
    let cache_root = temp_cache_root("clear");
    let map_tile_service = MapTileService::new(
        cache_root.clone(),
        format!(
            "http://127.0.0.1:{}/{{z}}/{{x}}/{{y}}.pbf",
            fake_upstream.port
        ),
        "openfreemap-planet".to_string(),
    )
    .expect("tile service");
    let server = VideoServerHandle::new();
    server
        .start_with_map_data(MapData::new(installed_styles(), map_tile_service.clone(), glyph_service()))
        .expect("server starts");
    let port = server.port().expect("server port");

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile
    );
    let obsolete = cache_root.join("obsolete-source/0/0");
    std::fs::create_dir_all(&obsolete).expect("create obsolete namespace");
    std::fs::write(obsolete.join("0.pbf.tmp"), b"interrupted").expect("write artifact");

    map_tile_service.clear().expect("clear tile cache");
    assert!(!cache_root.exists());

    assert_eq!(
        response_body(&request(port, "GET", "/tiles/2/1/3.pbf")),
        tile
    );
    assert!(cache_root.join("openfreemap-planet/2/1/3.pbf").exists());
    assert_eq!(fake_upstream.requests().len(), 2);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn clear_waits_for_active_tile_resolution_without_disrupting_its_response() {
    let tile = b"\x89PBF\r\n\x1a\nactive tile";
    let fake_upstream =
        FakeUpstream::start_with(vec![
            FakeResponse::pbf(tile, "public, max-age=3600").with_delay(Duration::from_millis(200))
        ]);
    let cache_root = temp_cache_root("clear-active");
    let map_tile_service = MapTileService::new(
        cache_root.clone(),
        format!(
            "http://127.0.0.1:{}/{{z}}/{{x}}/{{y}}.pbf",
            fake_upstream.port
        ),
        "openfreemap-planet".to_string(),
    )
    .expect("tile service");
    let server = VideoServerHandle::new();
    server
        .start_with_map_data(MapData::new(installed_styles(), map_tile_service.clone(), glyph_service()))
        .expect("server starts");
    let port = server.port().expect("server port");

    let active_request = std::thread::spawn(move || request(port, "GET", "/tiles/2/1/3.pbf"));
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while fake_upstream.requests().is_empty() && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(fake_upstream.requests().len(), 1);

    map_tile_service
        .clear()
        .expect("clear waits for active request");
    let response = active_request.join().expect("active request completes");
    assert!(response_headers(&response).starts_with("HTTP/1.1 200 OK"));
    assert_eq!(response_body(&response), tile);
    assert!(!cache_root.exists());
}

#[test]
fn failed_same_tile_request_does_not_poison_later_retry() {
    let tile = b"\x89PBF\r\n\x1a\nretry tile";
    let fake_upstream = FakeUpstream::start_with(vec![
        FakeResponse::empty(500).with_delay(Duration::from_millis(200)),
        FakeResponse::pbf(tile, "public, max-age=3600"),
    ]);
    let cache_root = temp_cache_root("failed-dedup-retry");
    let server = tile_server(&cache_root, &fake_upstream);
    let port = server.port().expect("server port");

    let failures = concurrent_requests(port, vec!["/tiles/2/1/3.pbf"; 2]);
    assert!(failures
        .iter()
        .all(|response| response_headers(response).starts_with("HTTP/1.1 502 Bad Gateway")));
    assert_eq!(fake_upstream.requests().len(), 1);

    let retry = request(port, "GET", "/tiles/2/1/3.pbf");
    assert_eq!(response_body(&retry), tile);
    assert_eq!(fake_upstream.requests().len(), 2);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

const SATELLITE: MapTileSource = MapTileSource::Satellite {
    max_zoom: 18,
    tile_size: 256,
};
/// Synthetic 256 and 512 pixel square tiles.
const PNG_TILE: &[u8] = include_bytes!("../tests/fixtures/satellite-tile-256.png");
const PNG_TILE_512: &[u8] = include_bytes!("../tests/fixtures/satellite-tile-512.png");
const JPEG_TILE: &[u8] = include_bytes!("../tests/fixtures/satellite-tile-256.jpg");

#[test]
fn satellite_tiles_are_served_in_their_format_from_their_own_namespace_and_budget() {
    let png = PNG_TILE.to_vec();
    let vector_upstream = FakeUpstream::start();
    let satellite_upstream =
        FakeUpstream::start_with(vec![FakeResponse::png(&png, "public, max-age=3600")]);
    let cache_root = temp_cache_root("satellite-serve");
    let (server, tiles) = satellite_server(&cache_root, &vector_upstream, &satellite_upstream);
    let port = server.port().expect("server port");

    let first = request(port, "GET", "/satellite-tiles/3/1/2");
    let headers = response_headers(&first);
    assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
    assert!(headers.contains("Content-Type: image/png"));
    assert!(headers.contains("X-OVRLEY-Cache: miss"));
    assert!(headers.contains("Access-Control-Allow-Origin: *"));
    assert_eq!(response_body(&first), png.as_slice());
    let satellite_requests = satellite_upstream.requests();
    assert_eq!(satellite_requests.len(), 1);
    assert!(satellite_requests[0].starts_with("GET /sat/3/1/2.png\n"));

    let payload = cache_root.join("satellite-256/3/1/2.raster");
    let sidecar = cache_root.join("satellite-256/3/1/2.raster.json");
    assert_eq!(std::fs::read(&payload).expect("cached raster"), png);
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sidecar).expect("raster metadata")).unwrap();
    assert_eq!(metadata["rasterFormat"], "png");

    let second = request(port, "GET", "/satellite-tiles/3/1/2");
    assert!(response_headers(&second).contains("X-OVRLEY-Cache: hit"));
    assert!(response_headers(&second).contains("Content-Type: image/png"));
    assert_eq!(response_body(&second), png.as_slice());
    assert_eq!(satellite_upstream.requests().len(), 1);

    // The same coordinates from the vector source are another tile, in another namespace.
    let vector = request(port, "GET", "/tiles/3/1/2.pbf");
    assert!(response_headers(&vector).contains("Content-Type: application/vnd.mapbox-vector-tile"));
    assert!(response_headers(&vector).contains("X-OVRLEY-Cache: miss"));
    assert_eq!(vector_upstream.requests().len(), 1);
    assert!(cache_root.join("openfreemap-planet/3/1/2.pbf").exists());
    let vector_metadata: serde_json::Value = serde_json::from_slice(
        &std::fs::read(cache_root.join("openfreemap-planet/3/1/2.pbf.json")).unwrap(),
    )
    .unwrap();
    assert!(vector_metadata.get("rasterFormat").is_none());

    let used = tiles.usage().expect("usage");
    let expected = cache_pair_size_with(&payload, "raster.json")
        + cache_pair_size(&cache_root.join("openfreemap-planet/3/1/2.pbf"));
    assert_eq!(serde_json::to_value(used).unwrap()["usedBytes"], expected);

    // A restart keeps both sources' tiles under the one budget.
    drop(server);
    let (restarted, restarted_tiles) =
        satellite_server(&cache_root, &vector_upstream, &satellite_upstream);
    assert!(payload.exists() && sidecar.exists());
    assert_eq!(
        serde_json::to_value(restarted_tiles.usage().unwrap()).unwrap()["usedBytes"],
        expected
    );
    let restarted_port = restarted.port().expect("server port");
    assert!(response_headers(&request(restarted_port, "GET", "/satellite-tiles/3/1/2"))
        .contains("X-OVRLEY-Cache: hit"));
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn satellite_routes_reject_requests_outside_the_configured_source() {
    let vector_upstream = FakeUpstream::start();
    let satellite_upstream = FakeUpstream::start();
    let cache_root = temp_cache_root("satellite-routes");
    let (server, _) = satellite_server(&cache_root, &vector_upstream, &satellite_upstream);
    let port = server.port().expect("server port");
    for path in [
        "/satellite-tiles/19/0/0",
        "/satellite-tiles/1/2/0",
        "/satellite-tiles/1/0/2",
        "/satellite-tiles/1/0/0.png",
        "/satellite-tiles/1/0/0.pbf",
        "/satellite-tiles/1/0",
        "/satellite-tiles/1/0/0/extra",
        "/satellite-tiles/1/0/0?key=1",
    ] {
        let response = request(port, "GET", path);
        assert!(
            response_headers(&response).starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for {path}"
        );
    }
    assert!(response_headers(&request(port, "POST", "/satellite-tiles/1/0/0"))
        .starts_with("HTTP/1.1 405 Method Not Allowed"));
    // Vector routes keep their own zoom limit.
    assert!(response_headers(&request(port, "GET", "/tiles/15/0/0.pbf"))
        .starts_with("HTTP/1.1 400 Bad Request"));
    assert!(satellite_upstream.requests().is_empty());
    assert!(vector_upstream.requests().is_empty());

    let unconfigured = tile_server(&temp_cache_root("satellite-unconfigured"), &vector_upstream);
    let unconfigured_port = unconfigured.port().expect("server port");
    assert!(response_headers(&request(unconfigured_port, "GET", "/satellite-tiles/1/0/0"))
        .starts_with("HTTP/1.1 404 Not Found"));
    assert!(vector_upstream.requests().is_empty());
}

#[test]
fn invalid_satellite_responses_are_neither_cached_nor_followed() {
    let png = PNG_TILE.to_vec();
    let oversized = vec![0_u8; 4 * 1024 * 1024 + 1];
    let vector_upstream = FakeUpstream::start();
    let satellite_upstream = FakeUpstream::start_with(vec![
        FakeResponse::text("not an image"),
        FakeResponse::png(&png, "public, max-age=3600").with_content_type("image/jpeg"),
        FakeResponse::png(PNG_TILE_512, "public, max-age=3600"),
        FakeResponse::png(b"\x89PNG\r\n\x1a\ntruncated", "public, max-age=3600"),
        FakeResponse::png(&oversized, "public, max-age=3600"),
        FakeResponse::empty(302).with_header("Location", "/sat/0/0/0.png"),
        FakeResponse::png(&png, "public, max-age=3600")
            .with_content_type("application/vnd.mapbox-vector-tile"),
    ]);
    let cache_root = temp_cache_root("satellite-invalid");
    let (server, _) = satellite_server(&cache_root, &vector_upstream, &satellite_upstream);
    let port = server.port().expect("server port");

    for attempt in 0..7 {
        let response = request(port, "GET", "/satellite-tiles/3/1/2");
        assert!(
            response_headers(&response).starts_with("HTTP/1.1 502 Bad Gateway"),
            "attempt {attempt}"
        );
        assert!(!cache_root.join("satellite-256/3/1/2.raster").exists());
        assert!(!cache_root.join("satellite-256/3/1/2.raster.json").exists());
    }
    // The redirect was not followed: one upstream request per attempt.
    assert_eq!(satellite_upstream.requests().len(), 7);
    std::fs::remove_dir_all(&cache_root).ok();
}

#[test]
fn satellite_errors_leave_the_provider_url_out() {
    let vector_upstream = FakeUpstream::start();
    let satellite_upstream =
        FakeUpstream::start_with(vec![FakeResponse::empty(302).with_header("Location", "/x")]);
    let cache_root = temp_cache_root("satellite-error-url");
    let tiles = satellite_tiles(&cache_root, &vector_upstream, satellite_upstream.port);
    let coordinates = TileCoordinates::for_source(SATELLITE, 3, 1, 2).unwrap();
    let redirect = tiles.resolve(SATELLITE, coordinates).err().expect("redirect fails");
    assert!(!redirect.contains("127.0.0.1") && !redirect.contains("/sat/"), "{redirect}");

    // Nothing listens on a port just released.
    let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let refused = satellite_tiles(&cache_root, &vector_upstream, closed_port);
    let error = refused.resolve(SATELLITE, coordinates).err().expect("refused");
    assert!(!error.contains("127.0.0.1") && !error.contains("/sat/"), "{error}");

    let other = MapTileSource::Satellite {
        max_zoom: 18,
        tile_size: 512,
    };
    assert!(tiles.resolve(other, coordinates).is_err());
    std::fs::remove_dir_all(&cache_root).ok();
}

#[test]
fn a_jpeg_satellite_tile_is_served_as_jpeg() {
    let vector_upstream = FakeUpstream::start();
    let satellite_upstream = FakeUpstream::start_with(vec![
        FakeResponse::png(JPEG_TILE, "public, max-age=3600").with_content_type("image/jpeg"),
    ]);
    let cache_root = temp_cache_root("satellite-jpeg");
    let (server, _) = satellite_server(&cache_root, &vector_upstream, &satellite_upstream);
    let port = server.port().expect("server port");

    for status in ["miss", "hit"] {
        let response = request(port, "GET", "/satellite-tiles/3/1/2");
        let headers = response_headers(&response);
        assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
        assert!(headers.contains("Content-Type: image/jpeg"));
        assert!(headers.contains(&format!("X-OVRLEY-Cache: {status}")));
        assert_eq!(response_body(&response), JPEG_TILE);
    }
    assert_eq!(satellite_upstream.requests().len(), 1);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn stale_satellite_tiles_are_refetched_unconditionally_and_never_served_stale() {
    let png = PNG_TILE.to_vec();
    let vector_upstream = FakeUpstream::start();
    let satellite_upstream = FakeUpstream::start_with(vec![
        FakeResponse::png(&png, "public, max-age=0").with_header("ETag", "\"sat-v1\""),
        FakeResponse::png(&png, "public, max-age=0")
            .with_header("ETag", "\"sat-v1\"")
            .with_header("Last-Modified", "Mon, 01 Jan 2024 00:00:00 GMT"),
        FakeResponse::empty(500),
    ]);
    let cache_root = temp_cache_root("satellite-stale");
    let (server, _) = satellite_server(&cache_root, &vector_upstream, &satellite_upstream);
    let port = server.port().expect("server port");
    let payload = cache_root.join("satellite-256/3/1/2.raster");

    for _ in 0..2 {
        assert!(response_headers(&request(port, "GET", "/satellite-tiles/3/1/2"))
            .contains("X-OVRLEY-Cache: miss"));
        assert!(payload.exists());
    }
    let failed = request(port, "GET", "/satellite-tiles/3/1/2");
    assert!(response_headers(&failed).starts_with("HTTP/1.1 502 Bad Gateway"));
    assert!(!payload.exists(), "the stale tile was discarded before the fetch");

    let requests = satellite_upstream.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        let request = request.to_ascii_lowercase();
        assert!(!request.contains("if-none-match:"), "{request}");
        assert!(!request.contains("if-modified-since:"), "{request}");
    }
    std::fs::remove_dir_all(&cache_root).ok();
}

#[test]
fn an_unsolicited_304_for_a_satellite_tile_is_an_error() {
    let png = PNG_TILE.to_vec();
    let vector_upstream = FakeUpstream::start();
    let satellite_upstream = FakeUpstream::start_with(vec![
        FakeResponse::empty(304).with_header("Cache-Control", "public, max-age=3600"),
        FakeResponse::png(&png, "public, max-age=0").with_header("ETag", "\"sat-v1\""),
        FakeResponse::empty(304)
            .with_header("Cache-Control", "public, max-age=3600")
            .with_header("ETag", "\"sat-v1\""),
    ]);
    let cache_root = temp_cache_root("satellite-304");
    let (server, _) = satellite_server(&cache_root, &vector_upstream, &satellite_upstream);
    let port = server.port().expect("server port");
    let payload = cache_root.join("satellite-256/3/1/2.raster");
    let sidecar = cache_root.join("satellite-256/3/1/2.raster.json");

    assert!(response_headers(&request(port, "GET", "/satellite-tiles/3/1/2"))
        .starts_with("HTTP/1.1 502 Bad Gateway"));
    assert!(!payload.exists() && !sidecar.exists());

    assert!(response_headers(&request(port, "GET", "/satellite-tiles/3/1/2"))
        .contains("X-OVRLEY-Cache: miss"));
    assert!(payload.exists());
    // The stale tile is gone before the 304, so nothing is served or kept.
    assert!(response_headers(&request(port, "GET", "/satellite-tiles/3/1/2"))
        .starts_with("HTTP/1.1 502 Bad Gateway"));
    assert!(!payload.exists() && !sidecar.exists());
    assert_eq!(satellite_upstream.requests().len(), 3);
    std::fs::remove_dir_all(&cache_root).ok();
}

#[test]
fn satellite_cache_control_directives_are_read_case_insensitively() {
    let png = PNG_TILE.to_vec();
    let vector_upstream = FakeUpstream::start();
    let satellite_upstream = FakeUpstream::start_with(vec![
        FakeResponse::png(&png, "Public, No-Store, Max-Age=3600"),
        FakeResponse::png(&png, "Public, No-Store, Max-Age=3600"),
        FakeResponse::png(&png, "No-Cache, Max-Age=3600"),
        FakeResponse::png(&png, "No-Cache, Max-Age=3600"),
        FakeResponse::png(&png, "PUBLIC")
            .with_header("Cache-Control", "Max-Age=3600"),
        FakeResponse::png(&png, "public, max-age=\"3600\""),
        FakeResponse::png(&png, "public, max-age=\"3600\""),
    ]);
    let cache_root = temp_cache_root("satellite-cache-control");
    let (server, _) = satellite_server(&cache_root, &vector_upstream, &satellite_upstream);
    let port = server.port().expect("server port");
    let cache_status = |path: &str| {
        let response = request(port, "GET", path);
        let headers = response_headers(&response);
        assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
        headers
            .lines()
            .find_map(|line| line.strip_prefix("X-OVRLEY-Cache: "))
            .expect("cache status")
            .to_string()
    };

    // No-Store: never written, fetched every time.
    assert_eq!(cache_status("/satellite-tiles/3/1/1"), "miss");
    assert!(!cache_root.join("satellite-256/3/1/1.raster").exists());
    assert_eq!(cache_status("/satellite-tiles/3/1/1"), "miss");
    // No-Cache: stored, but never fresh, so fetched again.
    assert_eq!(cache_status("/satellite-tiles/3/1/2"), "miss");
    assert_eq!(cache_status("/satellite-tiles/3/1/2"), "miss");
    // Directives across two headers, in any case, still make a fresh tile.
    assert_eq!(cache_status("/satellite-tiles/3/1/3"), "miss");
    assert_eq!(cache_status("/satellite-tiles/3/1/3"), "hit");
    // A quoted argument isn't split safely, so the response is treated as no-store.
    assert_eq!(cache_status("/satellite-tiles/3/1/4"), "miss");
    assert!(!cache_root.join("satellite-256/3/1/4.raster").exists());
    assert_eq!(cache_status("/satellite-tiles/3/1/4"), "miss");
    assert_eq!(satellite_upstream.requests().len(), 7);
    std::fs::remove_dir_all(&cache_root).ok();
}

#[test]
fn a_changed_satellite_provider_refetches_fresh_cached_tiles() {
    let png = PNG_TILE.to_vec();
    let vector_upstream = FakeUpstream::start();
    let old_provider =
        FakeUpstream::start_with(vec![FakeResponse::png(&png, "public, max-age=3600")]);
    let new_provider =
        FakeUpstream::start_with(vec![FakeResponse::png(&png, "public, max-age=3600")]);
    let cache_root = temp_cache_root("satellite-provider-change");
    let coordinates = TileCoordinates::for_source(SATELLITE, 3, 1, 2).unwrap();

    let old = satellite_tiles(&cache_root, &vector_upstream, old_provider.port);
    assert_eq!(old.resolve(SATELLITE, coordinates).unwrap().bytes, png);
    assert_eq!(
        old.resolve(SATELLITE, coordinates).unwrap().cache_status.as_header_value(),
        "hit"
    );
    assert_eq!(old_provider.requests().len(), 1);
    drop(old);

    let new = satellite_tiles(&cache_root, &vector_upstream, new_provider.port);
    // The fresh tile from the old provider fails the new URL's match, so it is fetched again.
    let payload = new.resolve(SATELLITE, coordinates).unwrap();
    assert_eq!(payload.cache_status.as_header_value(), "miss");
    assert_eq!(payload.bytes, png);
    assert_eq!(new_provider.requests().len(), 1);
    assert_eq!(old_provider.requests().len(), 1);
    assert_eq!(new.resolve(SATELLITE, coordinates).unwrap().cache_status.as_header_value(), "hit");
    assert_eq!(new_provider.requests().len(), 1);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

#[test]
fn concurrent_requests_for_one_tile_of_each_source_fetch_each_once() {
    let png = PNG_TILE.to_vec();
    let vector_upstream = FakeUpstream::start_with(vec![
        FakeResponse::default_pbf().with_delay(Duration::from_millis(200)),
    ]);
    let satellite_upstream = FakeUpstream::start_with(vec![
        FakeResponse::png(&png, "public, max-age=3600").with_delay(Duration::from_millis(200)),
    ]);
    let cache_root = temp_cache_root("satellite-in-flight");
    let (server, _) = satellite_server(&cache_root, &vector_upstream, &satellite_upstream);
    let port = server.port().expect("server port");

    let responses = concurrent_requests(
        port,
        vec![
            "/tiles/2/1/3.pbf",
            "/satellite-tiles/2/1/3",
            "/tiles/2/1/3.pbf",
            "/satellite-tiles/2/1/3",
        ],
    );
    assert!(responses
        .iter()
        .all(|response| response_headers(response).starts_with("HTTP/1.1 200 OK")));
    assert!(response_headers(&responses[1]).contains("Content-Type: image/png"));
    assert!(response_headers(&responses[0])
        .contains("Content-Type: application/vnd.mapbox-vector-tile"));
    assert_eq!(vector_upstream.requests().len(), 1);
    assert_eq!(satellite_upstream.requests().len(), 1);
    std::fs::remove_dir_all(cache_root).expect("remove tile cache");
}

/// A tile service whose satellite upstream is the fake server on `satellite_port`.
fn satellite_tiles(
    cache_root: &Path,
    vector_upstream: &FakeUpstream,
    satellite_port: u16,
) -> MapTileService {
    MapTileService::new_with_satellite(
        cache_root.to_path_buf(),
        format!("http://127.0.0.1:{}/{{z}}/{{x}}/{{y}}.pbf", vector_upstream.port),
        format!("http://127.0.0.1:{satellite_port}/sat/{{z}}/{{x}}/{{y}}.png"),
        18,
        256,
        DEFAULT_TILE_CACHE_LIMIT,
    )
    .expect("tile service")
}

fn satellite_server(
    cache_root: &Path,
    vector_upstream: &FakeUpstream,
    satellite_upstream: &FakeUpstream,
) -> (VideoServerHandle, MapTileService) {
    let tiles = satellite_tiles(cache_root, vector_upstream, satellite_upstream.port);
    let server = VideoServerHandle::new();
    server
        .start_with_map_data(MapData::new(installed_styles(), tiles.clone(), glyph_service()))
        .expect("server starts");
    (server, tiles)
}

fn tile_server(cache_root: &Path, upstream: &FakeUpstream) -> VideoServerHandle {
    let map_tile_service = MapTileService::new(
        cache_root.to_path_buf(),
        format!("http://127.0.0.1:{}/{{z}}/{{x}}/{{y}}.pbf", upstream.port),
        "openfreemap-planet".to_string(),
    )
    .expect("tile service");
    let server = VideoServerHandle::new();
    server
        .start_with_map_data(MapData::new(installed_styles(), map_tile_service, glyph_service()))
        .expect("server starts");
    server
}

fn tile_server_with_timeouts(
    cache_root: &Path,
    upstream: &FakeUpstream,
    request_timeout: Duration,
) -> VideoServerHandle {
    let map_tile_service = MapTileService::new_with_timeouts(
        cache_root.to_path_buf(),
        format!("http://127.0.0.1:{}/{{z}}/{{x}}/{{y}}.pbf", upstream.port),
        "openfreemap-planet".to_string(),
        request_timeout,
        request_timeout,
    )
    .expect("tile service");
    let server = VideoServerHandle::new();
    server
        .start_with_map_data(MapData::new(installed_styles(), map_tile_service, glyph_service()))
        .expect("server starts");
    server
}

fn temp_cache_root(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("ovrley-tile-cache-{label}-{}", Uuid::new_v4()))
}

/// The bundled styles, installed as the app installs them.
fn installed_styles() -> MapStyleRegistry {
    let user = temp_cache_root("user-styles");
    let styles = MapStyleRegistry::load(
        &MapStyleDirs {
            bundled: crate::runtime_paths::source_repo_root().join("assets").join("map-styles"),
            user: user.clone(),
        },
        None,
    )
    .expect("bundled styles");
    std::fs::remove_dir_all(user).expect("remove user styles");
    styles
}

/// The bundled map fonts, opened as the app opens them.
fn glyph_service() -> Arc<GlyphService> {
    let fonts = crate::runtime_paths::source_repo_root().join("fonts").join("map");
    Arc::new(GlyphService::open(&fonts).expect("bundled map fonts"))
}

fn cache_pair_size(payload: &PathBuf) -> u64 {
    cache_pair_size_with(payload, "pbf.json")
}

fn cache_pair_size_with(payload: &Path, sidecar_extension: &str) -> u64 {
    let metadata = payload.with_extension(sidecar_extension);
    std::fs::metadata(payload).expect("payload metadata").len()
        + std::fs::metadata(metadata).expect("sidecar metadata").len()
}

struct FakeUpstream {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    max_active: Arc<AtomicUsize>,
}

impl FakeUpstream {
    fn start() -> Self {
        Self::start_with(Vec::new())
    }

    fn start_with(responses: Vec<FakeResponse>) -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("fake upstream binds");
        let port = server
            .server_addr()
            .to_ip()
            .expect("upstream IP address")
            .port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded_requests = Arc::clone(&requests);
        let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let response_active = Arc::clone(&active);
        let response_max_active = Arc::clone(&max_active);
        std::thread::spawn(move || {
            while let Ok(request) = server.recv() {
                let mut record = format!("{} {}\n", request.method(), request.url());
                for header in request.headers() {
                    record.push_str(&format!("{}: {}\n", header.field, header.value));
                }
                recorded_requests
                    .lock()
                    .expect("request records")
                    .push(record);
                let response = responses
                    .lock()
                    .expect("fake responses")
                    .pop_front()
                    .unwrap_or_else(FakeResponse::default_pbf);
                let active = Arc::clone(&response_active);
                let max_active = Arc::clone(&response_max_active);
                std::thread::spawn(move || response.respond(request, &active, &max_active));
            }
        });
        Self {
            port,
            requests,
            max_active,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("request records").clone()
    }

    fn max_active(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
    }
}

#[derive(Clone)]
struct FakeResponse {
    status: u16,
    body: Vec<u8>,
    headers: Vec<(&'static str, &'static str)>,
    delay: Option<Duration>,
    disconnect: bool,
}

impl FakeResponse {
    fn default_pbf() -> Self {
        Self::pbf(
            b"\x89PBF\r\n\x1a\nOVRLEY tile fixture",
            "public, max-age=3600",
        )
    }

    fn pbf(body: &[u8], cache_control: &'static str) -> Self {
        Self {
            status: 200,
            body: body.to_vec(),
            headers: vec![
                ("Content-Type", "application/vnd.mapbox-vector-tile"),
                ("Cache-Control", cache_control),
            ],
            delay: None,
            disconnect: false,
        }
    }

    fn png(body: &[u8], cache_control: &'static str) -> Self {
        Self {
            status: 200,
            body: body.to_vec(),
            headers: vec![("Content-Type", "image/png"), ("Cache-Control", cache_control)],
            delay: None,
            disconnect: false,
        }
    }

    fn with_content_type(mut self, content_type: &'static str) -> Self {
        self.headers.retain(|(name, _)| *name != "Content-Type");
        self.headers.push(("Content-Type", content_type));
        self
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            headers: Vec::new(),
            delay: None,
            disconnect: false,
        }
    }

    fn text(body: &str) -> Self {
        Self {
            status: 200,
            body: body.as_bytes().to_vec(),
            headers: vec![("Content-Type", "text/plain")],
            delay: None,
            disconnect: false,
        }
    }

    fn disconnect() -> Self {
        Self {
            status: 0,
            body: Vec::new(),
            headers: Vec::new(),
            delay: None,
            disconnect: true,
        }
    }

    fn with_header(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    fn respond(self, request: tiny_http::Request, active: &AtomicUsize, max_active: &AtomicUsize) {
        let active_now = active.fetch_add(1, Ordering::SeqCst) + 1;
        max_active.fetch_max(active_now, Ordering::SeqCst);
        if let Some(delay) = self.delay {
            std::thread::sleep(delay);
        }
        if self.disconnect {
            active.fetch_sub(1, Ordering::SeqCst);
            return;
        }
        let mut response = tiny_http::Response::from_data(self.body)
            .with_status_code(tiny_http::StatusCode(self.status));
        for (name, value) in self.headers {
            response.add_header(
                tiny_http::Header::from_bytes(name, value).expect("fake response header"),
            );
        }
        let _ = request.respond(response);
        active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn concurrent_requests(port: u16, paths: Vec<&'static str>) -> Vec<Vec<u8>> {
    let barrier = Arc::new(Barrier::new(paths.len() + 1));
    let handles = paths
        .into_iter()
        .map(|path| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                request(port, "GET", path)
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    handles
        .into_iter()
        .map(|handle| handle.join().expect("request thread"))
        .collect()
}

fn request(port: u16, method: &str, path: &str) -> Vec<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect server");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set timeout");
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
    )
    .expect("write request");

    let mut response = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                response.extend_from_slice(&buffer[..count]);
                if response_is_complete(&response) {
                    break;
                }
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                panic!("timed out reading response")
            }
            Err(error) => panic!("read response: {error}"),
        }
    }
    response
}

fn response_is_complete(response: &[u8]) -> bool {
    let Some(header_end) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let headers = String::from_utf8_lossy(&response[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| line.strip_prefix("Content-Length: "))
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    response.len() >= header_end + 4 + content_length
}

fn response_headers(response: &[u8]) -> String {
    let marker = b"\r\n\r\n";
    let end = response
        .windows(marker.len())
        .position(|window| window == marker)
        .expect("response headers");
    String::from_utf8_lossy(&response[..end]).into_owned()
}

fn response_body(response: &[u8]) -> &[u8] {
    let marker = b"\r\n\r\n";
    let end = response
        .windows(marker.len())
        .position(|window| window == marker)
        .expect("response body");
    &response[end + marker.len()..]
}
