//! The optional satellite map: `satellite.json` in the user's OVRLEY folder, read once at startup.
//!
//! Without the file no satellite style is installed and nothing else changes. An invalid file
//! is rejected and reported at startup without disabling vector maps. It holds exactly these fields:
//!
//! - `tile_url`: an `https://` URL template on one fixed host, whose path holds `{z}`, `{x}` and `{y}`
//!   once each and no other placeholder, and no `.` or `..` segment (percent-encoded or not).
//!   Version 1 takes no credentials: a user name or password, a query or a fragment is refused, so
//!   no API key can be configured through it.
//! - `tile_size`: the tiles' edge in pixels, 256 or 512.
//! - `max_zoom`: the deepest zoom the provider serves, at most [`MAX_TILE_ZOOM`]. Deeper views
//!   overzoom it.
//! - `attribution`: the plain text credit the map shows. Not HTML. Its layout is neither shaped nor
//!   bidirectional, so version 1 takes printable Basic Latin and Latin-1 letters and signs only
//!   (such as `©`, `®`, `é`), without the invisible no-break space and soft hyphen.
//!
//! The URL stays in the shell: the preview reads the tiles from the loopback server, and fetch errors
//! leave it out.

use ovrley_map::{MapTileSource, MAX_TILE_ZOOM};
use serde::Deserialize;
use std::fs;
use std::path::Path;

const MAX_TILE_URL_BYTES: usize = 2048;
const MAX_ATTRIBUTION_CHARS: usize = 200;
const TILE_URL_PLACEHOLDERS: [&str; 3] = ["{z}", "{x}", "{y}"];

/// `satellite.json` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SatelliteFile {
    tile_url: String,
    tile_size: u16,
    max_zoom: u8,
    attribution: String,
}

/// A validated satellite provider.
pub(crate) struct SatelliteConfig {
    tile_url: String,
    tile_size: u16,
    max_zoom: u8,
    attribution: String,
}

impl SatelliteConfig {
    /// The upstream URL template, with `{z}`, `{x}` and `{y}` in its path.
    pub(crate) fn tile_url(&self) -> &str {
        &self.tile_url
    }

    pub(crate) fn source(&self) -> MapTileSource {
        MapTileSource::Satellite {
            max_zoom: self.max_zoom,
            tile_size: self.tile_size,
        }
    }

    pub(crate) fn tile_size(&self) -> u16 {
        self.tile_size
    }

    pub(crate) fn max_zoom(&self) -> u8 {
        self.max_zoom
    }

    /// Plain text, never empty.
    pub(crate) fn attribution(&self) -> &str {
        &self.attribution
    }
}

/// The provider in `path`, `None` when there is no such file, or why the file is invalid.
pub(crate) fn load(path: &Path) -> Result<Option<SatelliteConfig>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Satellite map config {} is not readable: {error}",
                path.display()
            ))
        }
    };
    parse(&bytes)
        .map(Some)
        .map_err(|reason| format!("Satellite map config {} is invalid: {reason}", path.display()))
}

fn parse(bytes: &[u8]) -> Result<SatelliteConfig, String> {
    let file: SatelliteFile = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    validate_tile_url(&file.tile_url)?;
    if file.tile_size != 256 && file.tile_size != 512 {
        return Err(format!("tile_size {} must be 256 or 512", file.tile_size));
    }
    if file.max_zoom > MAX_TILE_ZOOM {
        return Err(format!(
            "max_zoom {} must be at most {MAX_TILE_ZOOM}",
            file.max_zoom
        ));
    }
    validate_attribution(&file.attribution)?;
    Ok(SatelliteConfig {
        tile_url: file.tile_url,
        tile_size: file.tile_size,
        max_zoom: file.max_zoom,
        attribution: file.attribution,
    })
}

/// Errors name the rule, never the URL.
fn validate_tile_url(tile_url: &str) -> Result<(), String> {
    if tile_url.len() > MAX_TILE_URL_BYTES {
        return Err(format!(
            "tile_url must be at most {MAX_TILE_URL_BYTES} bytes"
        ));
    }
    if tile_url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return Err("tile_url must not contain whitespace, control characters or '\\'".to_string());
    }
    if tile_url.contains(['?', '#']) {
        return Err(
            "tile_url must not have a query or fragment: credentials are not supported".to_string(),
        );
    }
    let rest = tile_url
        .strip_prefix("https://")
        .ok_or("tile_url must start with https://")?;
    let (authority, path) = rest
        .split_once('/')
        .ok_or("tile_url must have a path holding {z}, {x} and {y}")?;
    if authority.is_empty() || authority.contains(['@', '{', '}']) {
        return Err(
            "tile_url must name one fixed host, without a user name or password".to_string(),
        );
    }
    if TILE_URL_PLACEHOLDERS
        .iter()
        .any(|placeholder| path.matches(placeholder).count() != 1)
    {
        return Err("tile_url's path must hold {z}, {x} and {y} once each".to_string());
    }
    let without_placeholders = TILE_URL_PLACEHOLDERS
        .iter()
        .fold(path.to_string(), |path, placeholder| path.replace(placeholder, ""));
    if without_placeholders.contains(['{', '}']) {
        return Err("tile_url must have no placeholder other than {z}, {x} and {y}".to_string());
    }
    // URL parsing would resolve these away, so the request path would differ from the template's.
    if path.split('/').any(|segment| {
        let segment = segment.to_ascii_lowercase().replace("%2e", ".");
        segment == "." || segment == ".."
    }) {
        return Err(
            "tile_url's path must not have '.' or '..' segments, percent-encoded or not".to_string(),
        );
    }

    let sample = TILE_URL_PLACEHOLDERS
        .iter()
        .fold(tile_url.to_string(), |url, placeholder| url.replace(placeholder, "0"));
    let url = reqwest::Url::parse(&sample)
        .map_err(|error| format!("tile_url is not a valid URL: {error}"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "tile_url must be an https URL on one host, without credentials, query or fragment"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_attribution(attribution: &str) -> Result<(), String> {
    if attribution.trim().is_empty() {
        return Err("attribution must not be empty".to_string());
    }
    if attribution.trim() != attribution {
        return Err("attribution must not start or end with whitespace".to_string());
    }
    if attribution.chars().count() > MAX_ATTRIBUTION_CHARS {
        return Err(format!(
            "attribution must be at most {MAX_ATTRIBUTION_CHARS} characters"
        ));
    }
    if let Some(unsupported) = attribution.chars().find(|&c| !is_attribution_char(c)) {
        return Err(format!(
            "attribution must be printable Basic Latin or Latin-1 text (such as ©, ®, é); \
             {unsupported:?} (U+{:04X}) is not supported",
            u32::from(unsupported)
        ));
    }
    Ok(())
}

/// Printable Basic Latin, and Latin-1 from `¡` on except the soft hyphen.
fn is_attribution_char(c: char) -> bool {
    matches!(c, ' '..='~' | '\u{A1}'..='\u{FF}') && c != '\u{AD}'
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value as Json};
    use uuid::Uuid;

    fn valid() -> Json {
        json!({
            "tile_url": "https://tiles.example.com/imagery/{z}/{y}/{x}.jpg",
            "tile_size": 256,
            "max_zoom": 19,
            "attribution": "Imagery © Example",
        })
    }

    fn parse_json(file: &Json) -> Result<SatelliteConfig, String> {
        parse(&serde_json::to_vec(file).unwrap())
    }

    fn with(field: &str, value: Json) -> Json {
        let mut file = valid();
        file[field] = value;
        file
    }

    #[test]
    fn a_valid_file_parses_to_its_source() {
        let config = parse_json(&valid()).unwrap();
        assert_eq!(
            config.tile_url(),
            "https://tiles.example.com/imagery/{z}/{y}/{x}.jpg"
        );
        assert!(
            config.source()
                == MapTileSource::Satellite {
                    max_zoom: 19,
                    tile_size: 256
                }
        );
        assert_eq!(config.attribution(), "Imagery © Example");
        assert!(parse_json(&with("tile_size", json!(512))).is_ok());
        assert!(parse_json(&with("max_zoom", json!(0))).is_ok());
        assert!(parse_json(&with(
            "tile_url",
            json!("https://tiles.example.com:8443/{z}/{x}/{y}")
        ))
        .is_ok());
        assert!(parse_json(&with(
            "tile_url",
            json!("https://tiles.example.com/v1.0/..x/{z}/{x}/{y}.jpg")
        ))
        .is_ok());
    }

    #[test]
    fn a_missing_file_installs_nothing_and_a_malformed_one_fails() {
        let dir = std::env::temp_dir().join(format!("ovrley-satellite-config-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("satellite.json");
        assert!(load(&path).unwrap().is_none());

        fs::write(&path, b"{ not json").unwrap();
        assert!(load(&path).err().unwrap().contains("is invalid"));

        fs::write(&path, serde_json::to_vec(&valid()).unwrap()).unwrap();
        assert!(load(&path).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fields_are_strict() {
        let mut unknown = valid();
        unknown["api_key"] = json!("secret");
        assert!(parse_json(&unknown).is_err());
        for field in ["tile_url", "tile_size", "max_zoom", "attribution"] {
            let mut missing = valid();
            missing.as_object_mut().unwrap().remove(field);
            assert!(parse_json(&missing).is_err(), "{field}");
        }
        for tile_size in [json!(128), json!(384), json!(1024), json!("256"), json!(256.0)] {
            assert!(parse_json(&with("tile_size", tile_size.clone())).is_err(), "{tile_size}");
        }
        for max_zoom in [json!(20), json!(-1), json!(300), json!("19")] {
            assert!(parse_json(&with("max_zoom", max_zoom.clone())).is_err(), "{max_zoom}");
        }
    }

    #[test]
    fn tile_url_is_an_https_template_on_a_fixed_host_without_credentials() {
        for tile_url in [
            "http://tiles.example.com/{z}/{x}/{y}",
            "HTTPS://tiles.example.com/{z}/{x}/{y}",
            "ftp://tiles.example.com/{z}/{x}/{y}",
            "https://tiles.example.com",
            "https:///{z}/{x}/{y}",
            "https://user:pass@tiles.example.com/{z}/{x}/{y}",
            "https://user@tiles.example.com/{z}/{x}/{y}",
            "https://tiles.example.com/{z}/{x}/{y}?key=secret",
            "https://tiles.example.com/{z}/{x}/{y}?",
            "https://tiles.example.com/{z}/{x}/{y}#key",
            "https://{z}.tiles.example.com/{z}/{x}/{y}",
            "https://{s}.tiles.example.com/{z}/{x}/{y}",
            "https://tiles.example.com/{z}/{x}",
            "https://tiles.example.com/{z}/{x}/{y}/{y}",
            "https://tiles.example.com/{z}/{x}/{y}/{s}",
            "https://tiles.example.com/{z}/{x}/{-y}",
            "https://tiles.example.com/{z}/{x}/{y} ",
            "https://tiles.example.com/{z}/\t{x}/{y}",
            "https://evil.example\\@tiles.example.com/{z}/{x}/{y}",
            "https://exa mple.com/{z}/{x}/{y}",
            "https://tiles.example.com/a/../{z}/{x}/{y}",
            "https://tiles.example.com/./{z}/{x}/{y}",
            "https://tiles.example.com/{z}/{x}/{y}/..",
            "https://tiles.example.com/%2e%2E/{z}/{x}/{y}",
            "https://tiles.example.com/.%2e/{z}/{x}/{y}",
            "https://tiles.example.com/%2E./{z}/{x}/{y}",
            "https://tiles.example.com/%2e/{z}/{x}/{y}",
            "",
        ] {
            let error = parse_json(&with("tile_url", json!(tile_url))).err();
            assert!(error.is_some(), "{tile_url:?}");
            assert!(!error.unwrap().contains("secret"), "{tile_url:?}");
        }
        let long = format!("https://tiles.example.com/{}/{{z}}/{{x}}/{{y}}", "a".repeat(2048));
        assert!(parse_json(&with("tile_url", json!(long))).is_err());
    }

    #[test]
    fn attribution_is_short_plain_text() {
        for attribution in [
            json!(""),
            json!("   "),
            json!(" Example"),
            json!("Example\n"),
            json!("Exam\u{7}ple"),
            json!("Imagery\u{A0}Example"),
            json!("Imagery\u{AD}Example"),
            json!("Imagery — Example"),
            json!("a".repeat(201)),
            json!(42),
        ] {
            assert!(parse_json(&with("attribution", attribution.clone())).is_err(), "{attribution}");
        }
        assert!(parse_json(&with("attribution", json!("a".repeat(200)))).is_ok());
        assert!(parse_json(&with("attribution", json!("© Éxample® ¡Olé! ~ {x}"))).is_ok());
    }

    #[test]
    fn attribution_in_a_right_to_left_or_other_unshaped_script_is_refused() {
        for attribution in ["صور © مثال", "תמונות © דוגמה", "Imagery \u{200F}Example", "衛星画像"] {
            let error = parse_json(&with("attribution", json!(attribution)))
                .err()
                .unwrap_or_else(|| panic!("{attribution:?} must be refused"));
            assert!(error.contains("Basic Latin or Latin-1"), "{error}");
        }
    }
}
