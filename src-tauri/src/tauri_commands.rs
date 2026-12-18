//! Tauri command wrappers for the application shell.
//!
//! Owns: all `#[tauri::command]` functions that delegate to core commands/services,
//!       plus the shared serializer helper that eliminates repeated JSON-string
//!       serialization boilerplate.
//! Does not own: file-system commands — those live in `file_ops.rs`.
//!       Domain logic, path construction, and preview import helpers live in
//!       `runtime_paths`, `preview_import`, and `ovrley_core` respectively.
//!
//! Allowed dependencies: `ovrley_core::commands`, `runtime_paths`, `preview_import`,
//!       `tauri`, `serde_json`.
//! Forbidden dependencies: none (this is the Tauri boundary layer and may import
//!       from any shell module).

use crate::distribution::DistributionKind;
use crate::map_cache_settings;
use crate::map_styles::MapData;
use crate::map_tile_service::TileCacheUsage;
use crate::preview_import::{content_type_for_path, preview_warnings_for_metadata};
use crate::runtime_paths;
use crate::video_server::VideoServerHandle;
use crate::BackendState;
use ovrley_core::activity::finalize::FinalizeActivityResponse;
use ovrley_core::commands;
use ovrley_core::error::{CoreError, RenderPathError};
use ovrley_core::output::RenderOutputKind;
use ovrley_core::render_jobs::inspection::InspectionSourceSelection;
use ovrley_core::render_jobs::{
    batch::BatchServiceError,
    contracts::{BatchAcceptance, BatchEncodingSettings, BatchRenderRequest, BatchSnapshot},
    planning::plan_batch_configuration,
};
use ovrley_map::MapStyleCatalog;
use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::AppHandle;

const WINDOWS_HEVC_EXTENSION_URL: &str = "https://apps.microsoft.com/detail/9nmzlz57r3t7";

/// Shared ingress and resource retention run off the shell's async executor.
/// Queue execution and every lifecycle transition remain core-owned.
#[tauri::command]
pub(crate) async fn backend_submit_batch(
    app: AppHandle,
    state: tauri::State<'_, BackendState>,
    raster_resources: tauri::State<'_, crate::raster_resources::RasterResources>,
    map_data: tauri::State<'_, MapData>,
    request: BatchRenderRequest,
) -> Result<BatchAcceptance, BatchServiceError> {
    let paths = runtime_paths::app_paths(&app)
        .map_err(|message| BatchServiceError::InvalidRequest { message })?;
    let resources = raster_resources.inner().clone();
    let map_source = map_data.map_source();
    let service = state.render_execution.clone();
    let inspection = state.video_inspection.clone();
    tauri::async_runtime::spawn_blocking(move || {
        service.submit_batch(
            &paths,
            &inspection,
            request,
            Some(&resources),
            Some(map_source),
        )
    })
    .await
    .map_err(|error| BatchServiceError::DispatchFailed {
        message: error.to_string(),
    })?
}

#[tauri::command]
pub(crate) fn backend_batch_snapshot(
    state: tauri::State<'_, BackendState>,
    batch_id: String,
) -> Result<BatchSnapshot, BatchServiceError> {
    state.render_execution.batch_snapshot(&batch_id)
}

#[tauri::command]
pub(crate) fn backend_cancel_batch(
    state: tauri::State<'_, BackendState>,
    batch_id: String,
) -> Result<BatchSnapshot, BatchServiceError> {
    state.render_execution.cancel_batch(&batch_id)
}

/// Serializes a `Serialize` value into a JSON string or maps an error to a
/// `String`, consolidating the repeated `.map_err(|e| e.to_string())?;
/// serde_json::to_string(...).map_err(...)` pattern used by most commands.
fn serialize_command_result<T: serde::Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| error.to_string())
}

/// Helper: calls a core command returning a `Serialize` value, maps errors
/// through `.to_string()`, then serializes the result into a JSON string.
fn call_and_serialize<T: serde::Serialize>(
    result: Result<T, impl ToString>,
) -> Result<String, String> {
    serialize_command_result(&result.map_err(|e| e.to_string())?)
}

#[derive(Debug, Serialize)]
#[serde(tag = "code")]
pub(crate) enum BackendRenderError {
    #[serde(rename = "already_exists")]
    AlreadyExists { message: String },
    #[serde(rename = "output_error")]
    OutputError {
        #[serde(flatten)]
        error: RenderPathError,
    },
    #[serde(rename = "render_error")]
    RenderError { message: String },
}

impl BackendRenderError {
    fn from_core(error: CoreError) -> Self {
        match error {
            CoreError::OutputExists(message) => Self::AlreadyExists { message },
            CoreError::OutputIo { path, source } => Self::OutputError {
                error: RenderPathError::output_io(path, source),
            },
            CoreError::OutputInvalid(error) => Self::OutputError { error },
            error => Self::RenderError {
                message: error.to_string(),
            },
        }
    }
}

/// Returns a basic backend health payload for the frontend runtime check.
#[tauri::command]
pub(crate) async fn backend_health(app: AppHandle) -> Result<String, String> {
    serialize_command_result(&commands::backend_health(&runtime_paths::app_paths(&app)?))
}

/// Returns the current operating system identifier used for platform-specific UI.
#[tauri::command]
pub(crate) async fn backend_current_os() -> Result<String, String> {
    serialize_command_result(&commands::backend_current_os())
}

/// Returns the distribution mode detected during Rust startup.
#[tauri::command]
pub(crate) async fn backend_distribution_kind(
    state: tauri::State<'_, DistributionKind>,
) -> Result<DistributionKind, String> {
    Ok(*state)
}

/// Opens the official Microsoft Store page for Windows HEVC playback support.
#[tauri::command]
pub(crate) async fn backend_open_hevc_support() -> Result<(), String> {
    open::that(WINDOWS_HEVC_EXTENSION_URL).map_err(|error| error.to_string())
}

/// Lists bundled and system fonts available to the backend renderer.
#[tauri::command]
pub(crate) async fn backend_list_system_fonts(app: AppHandle) -> Result<String, String> {
    call_and_serialize(commands::backend_list_system_fonts(
        &runtime_paths::app_paths(&app)?,
    ))
}

#[tauri::command]
pub(crate) async fn backend_font_capabilities(
    app: AppHandle,
    font_id: String,
) -> Result<String, String> {
    call_and_serialize(commands::backend_font_capabilities(
        &runtime_paths::app_paths(&app)?,
        &font_id,
    ))
}

#[tauri::command]
pub(crate) async fn backend_font_data(
    app: AppHandle,
    font_id: String,
    face_index: usize,
) -> Result<tauri::ipc::Response, String> {
    commands::backend_font_data(&runtime_paths::app_paths(&app)?, &font_id, face_index)
        .map(tauri::ipc::Response::new)
        .map_err(|error| error.to_string())
}

/// Starts an overlay video render from serialized scene config and activity data.
///
/// The native execution service owns preparation, rendering, and cancellation.
#[tauri::command]
pub(crate) async fn backend_render(
    app: AppHandle,
    state: tauri::State<'_, BackendState>,
    raster_resources: tauri::State<'_, crate::raster_resources::RasterResources>,
    map_data: tauri::State<'_, MapData>,
    config_json: String,
    parsed_activity_json: String,
    output_path: String,
    overwrite: bool,
) -> Result<String, BackendRenderError> {
    let paths = runtime_paths::app_paths(&app)
        .map_err(|message| BackendRenderError::RenderError { message })?;
    let result = state
        .render_execution
        .submit_single(
            &paths,
            &config_json,
            &parsed_activity_json,
            &output_path,
            overwrite,
            Some(&*raster_resources),
            Some(map_data.map_source()),
        )
        .map_err(BackendRenderError::from_core)?;
    serialize_command_result(&result).map_err(|message| BackendRenderError::RenderError { message })
}

/// Parses a native CSV path through the core columnar activity pipeline.
#[tauri::command]
pub(crate) async fn backend_parse_csv_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    previews.retain(
        commands::backend_parse_csv_activity(&runtime_paths::app_paths(&app)?, &path)
            .map_err(|error| error.to_string())?,
    )
}

/// Parses a native VBO path through the core columnar activity pipeline.
#[tauri::command]
pub(crate) async fn backend_parse_vbo_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    previews.retain(
        commands::backend_parse_vbo_activity(&runtime_paths::app_paths(&app)?, &path)
            .map_err(|error| error.to_string())?,
    )
}

/// Parses a native TCX path through the shared activity finalizer.
#[tauri::command]
pub(crate) async fn backend_parse_tcx_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    previews.retain(
        commands::backend_parse_tcx_activity(&runtime_paths::app_paths(&app)?, &path)
            .map_err(|error| error.to_string())?,
    )
}

/// Parses a native GPX path through the shared activity finalizer.
#[tauri::command]
pub(crate) async fn backend_parse_gpx_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    previews.retain(
        commands::backend_parse_gpx_activity(&runtime_paths::app_paths(&app)?, &path)
            .map_err(|error| error.to_string())?,
    )
}

/// Parses a native FIT path through the shared activity finalizer.
#[tauri::command]
pub(crate) async fn backend_parse_fit_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    previews.retain(
        commands::backend_parse_fit_activity(&runtime_paths::app_paths(&app)?, &path)
            .map_err(|error| error.to_string())?,
    )
}

/// Parses a native IGC path through the shared activity finalizer.
#[tauri::command]
pub(crate) async fn backend_parse_igc_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    previews.retain(
        commands::backend_parse_igc_activity(&runtime_paths::app_paths(&app)?, &path)
            .map_err(|error| error.to_string())?,
    )
}

/// Parses a native DJI SRT path through the shared activity finalizer.
#[tauri::command]
pub(crate) async fn backend_parse_srt_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    previews.retain(
        commands::backend_parse_srt_activity(&runtime_paths::app_paths(&app)?, &path)
            .map_err(|error| error.to_string())?,
    )
}

/// Advertises the optional transport stream parser to the activity picker.
#[tauri::command]
pub(crate) fn backend_misb_klv_enabled() -> bool {
    cfg!(feature = "misb-klv")
}

/// Retains MISB samples for preview in the same way as the other native parsers.
#[tauri::command]
pub(crate) async fn backend_parse_misb_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    #[cfg(feature = "misb-klv")]
    {
        previews.retain(
            commands::backend_parse_misb_activity(&runtime_paths::app_paths(&app)?, &path)
                .map_err(|error| error.to_string())?,
        )
    }
    #[cfg(not(feature = "misb-klv"))]
    {
        let _ = (app, previews, path);
        Err("MISB transport stream import requires a build with the misb-klv feature.".into())
    }
}

/// Parses a native UDDF dive through the shared activity finalizer.
#[tauri::command]
pub(crate) async fn backend_parse_uddf_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    previews.retain(
        commands::backend_parse_uddf_activity(&runtime_paths::app_paths(&app)?, &path)
            .map_err(|error| error.to_string())?,
    )
}

/// Parses a native Subsurface XML/SSRF dive through the shared finalizer.
#[tauri::command]
pub(crate) async fn backend_parse_subsurface_activity(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    path: String,
) -> Result<FinalizeActivityResponse, String> {
    previews.retain(
        commands::backend_parse_subsurface_activity(&runtime_paths::app_paths(&app)?, &path)
            .map_err(|error| error.to_string())?,
    )
}

/// Renders one transparent preview PNG for the requested second.
#[tauri::command]
pub(crate) async fn backend_render_preview_frame(
    app: AppHandle,
    raster_resources: tauri::State<'_, crate::raster_resources::RasterResources>,
    map_data: tauri::State<'_, MapData>,
    config_json: String,
    parsed_activity_json: String,
    second: f64,
) -> Result<String, String> {
    #[cfg(debug_assertions)]
    {
        call_and_serialize(commands::backend_render_preview_frame(
            &runtime_paths::app_paths(&app)?,
            &config_json,
            &parsed_activity_json,
            second,
            Some(&*raster_resources),
            Some(&map_data.map_source()),
        ))
    }

    #[cfg(not(debug_assertions))]
    {
        let _ = app;
        let _ = config_json;
        let _ = parsed_activity_json;
        let _ = second;
        let _ = raster_resources;
        Err("Preview-frame rendering is only available in debug builds.".to_string())
    }
}

/// Returns progress for the currently active or most recent render job.
#[tauri::command]
pub(crate) async fn backend_progress(
    state: tauri::State<'_, BackendState>,
) -> Result<String, String> {
    serialize_command_result(&state.render_execution.progress())
}

/// Opens the remembered render output directory in the platform file manager.
#[tauri::command]
pub(crate) async fn backend_open_output_directory(
    app: AppHandle,
    directory: Option<String>,
) -> Result<String, String> {
    call_and_serialize(commands::backend_open_output_directory(
        &runtime_paths::app_paths(&app)?,
        directory.as_deref(),
    ))
}

/// Returns a fresh suggested render output path.
#[tauri::command]
pub(crate) async fn backend_suggest_output_path(
    app: AppHandle,
    output_kind: RenderOutputKind,
    remembered_directory: Option<String>,
) -> Result<String, String> {
    let path = commands::backend_suggest_output_path(
        &runtime_paths::app_paths(&app)?,
        output_kind,
        remembered_directory.as_deref(),
    )
    .map_err(|error| error.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

/// Opens the application's templates directory in the platform file manager.
#[tauri::command]
pub(crate) async fn backend_open_templates(app: AppHandle) -> Result<String, String> {
    call_and_serialize(commands::backend_open_templates(&runtime_paths::app_paths(
        &app,
    )?))
}

/// Opens a rendered video file from the output directory.
#[tauri::command]
pub(crate) async fn backend_open_video(output_path: String) -> Result<String, String> {
    call_and_serialize(commands::backend_open_video(&output_path))
}

/// Lists bundled and user-created overlay templates.
#[tauri::command]
pub(crate) async fn backend_list_templates(app: AppHandle) -> Result<String, String> {
    call_and_serialize(commands::backend_list_templates(&runtime_paths::app_paths(
        &app,
    )?))
}

/// Reads one overlay template by filename.
#[tauri::command]
pub(crate) async fn backend_get_template(
    app: AppHandle,
    filename: String,
) -> Result<String, String> {
    commands::backend_get_template(&runtime_paths::app_paths(&app)?, &filename)
        .map_err(|e| e.to_string())
}

/// Requests cancellation for the active render job.
#[tauri::command]
pub(crate) async fn backend_cancel(
    state: tauri::State<'_, BackendState>,
) -> Result<String, String> {
    let message = if state.render_execution.cancel() {
        "Cancellation requested"
    } else {
        "No active render"
    };
    serialize_command_result(&serde_json::json!({ "success": true, "message": message }))
}

/// Probes a video file with ffprobe and returns serialized metadata.
///
/// This command is retained for diagnostics; the normal import path uses the
/// same core probe through `backend_import_preview_video`.
#[tauri::command]
pub(crate) async fn backend_probe_video(
    app: AppHandle,
    file_path: String,
) -> Result<String, String> {
    call_and_serialize(commands::backend_probe_video(
        &runtime_paths::app_paths(&app)?,
        &file_path,
    ))
}

#[tauri::command]
pub(crate) fn backend_create_video_inspection(
    state: tauri::State<'_, BackendState>,
) -> Result<String, String> {
    serialize_command_result(&state.video_inspection.create_session())
}

/// The core service bounds probing; blocking media work runs off the IPC thread.
#[tauri::command]
pub(crate) async fn backend_inspect_video_source(
    app: AppHandle,
    state: tauri::State<'_, BackendState>,
    inspection_id: String,
    path: String,
) -> Result<String, String> {
    let paths = runtime_paths::app_paths(&app)?;
    let service = state.video_inspection.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        service.inspect_source(&paths, &inspection_id, &path)
    })
    .await
    .map_err(|error| error.to_string())?;
    call_and_serialize(result)
}

#[tauri::command]
pub(crate) async fn backend_plan_batch_outputs(
    state: tauri::State<'_, BackendState>,
    selection: InspectionSourceSelection,
    encoding: BatchEncodingSettings,
    output_directory: String,
) -> Result<String, BackendRenderError> {
    let service = state.video_inspection.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        plan_batch_configuration(
            &service,
            &selection,
            &encoding,
            Path::new(&output_directory),
        )
    })
    .await
    .map_err(|error| BackendRenderError::RenderError {
        message: error.to_string(),
    })?;
    let result = result.map_err(BackendRenderError::from_core)?;
    serialize_command_result(&result).map_err(|message| BackendRenderError::RenderError { message })
}

#[tauri::command]
pub(crate) fn backend_dispose_video_inspection(
    state: tauri::State<'_, BackendState>,
    inspection_id: String,
) {
    state.video_inspection.dispose_session(&inspection_id);
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportPreviewVideoResponse {
    import_id: String,
    preview_url: String,
    metadata: serde_json::Value,
    warnings: Vec<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RegisterPreviewVideoResponse {
    import_id: String,
    preview_url: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PreparePreviewVideoResponse {
    metadata: serde_json::Value,
    warnings: Vec<String>,
}

fn prepare_preview_video(
    app: &AppHandle,
    path: &str,
) -> Result<PreparePreviewVideoResponse, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("Failed to read video file metadata: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("Video path is not a file: {path}"));
    }
    let video_metadata = commands::backend_probe_video(&runtime_paths::app_paths(app)?, path)
        .map_err(|error| error.to_string())?;
    Ok(PreparePreviewVideoResponse {
        warnings: preview_warnings_for_metadata(&video_metadata),
        metadata: video_metadata,
    })
}

/// Probes a project video without changing the active preview registration.
#[tauri::command]
pub(crate) async fn backend_prepare_preview_video(
    app: AppHandle,
    path: String,
) -> Result<String, String> {
    serialize_command_result(&prepare_preview_video(&app, &path)?)
}

fn register_preview_video(
    state: &VideoServerHandle,
    path: String,
) -> Result<RegisterPreviewVideoResponse, String> {
    let preview_url = state.set_video(PathBuf::from(&path), content_type_for_path(&path))?;
    let import_id = preview_url
        .rsplit('/')
        .next()
        .ok_or_else(|| "Failed to read import ID from preview URL".to_string())?
        .to_string();
    Ok(RegisterPreviewVideoResponse {
        import_id,
        preview_url,
    })
}

/// Registers an already-probed video with the preview server.
///
/// Project loading probes sources in parallel before entering its commit
/// phase. This command performs only the fast, fallible preview registration.
#[tauri::command]
pub(crate) async fn backend_register_preview_video(
    state: tauri::State<'_, VideoServerHandle>,
    path: String,
) -> Result<String, String> {
    serialize_command_result(&register_preview_video(&state, path)?)
}

/// Imports a local video into the HTTP preview server and returns preview state.
///
/// The original filesystem path remains the source of truth for export. The
/// returned `preview_url` is only for native `<video>` preview playback.
#[tauri::command]
pub(crate) async fn backend_import_preview_video(
    app: AppHandle,
    state: tauri::State<'_, VideoServerHandle>,
    path: String,
) -> Result<String, String> {
    let prepared = prepare_preview_video(&app, &path)?;
    let registration = register_preview_video(&state, path)?;
    let response = ImportPreviewVideoResponse {
        import_id: registration.import_id,
        preview_url: registration.preview_url,
        warnings: prepared.warnings,
        metadata: prepared.metadata,
    };

    serialize_command_result(&response)
}

/// Extracts embedded telemetry from an imported video source.
///
/// This is intentionally separate from preview import so a failed telemetry
/// parse does not prevent video playback; the frontend can call it
/// opportunistically after the preview video is registered.
#[tauri::command]
pub(crate) async fn backend_extract_video_telemetry(
    app: AppHandle,
    previews: tauri::State<'_, crate::widget_preview::PreviewActivities>,
    file_path: String,
) -> Result<Option<FinalizeActivityResponse>, String> {
    commands::backend_extract_video_telemetry(&runtime_paths::app_paths(&app)?, &file_path)
        .map_err(|error| error.to_string())?
        .map(|response| previews.retain(response))
        .transpose()
}

/// Clears the currently registered local HTTP preview video.
///
/// Any previously issued `/video/<import_id>` URL becomes invalid after this
/// command because the server only serves the current import.
#[tauri::command]
pub(crate) async fn backend_clear_preview_video(
    state: tauri::State<'_, VideoServerHandle>,
) -> Result<String, String> {
    state.clear_video()?;
    Ok("null".to_string())
}

/// Returns diagnostic state for the currently registered preview video.
///
/// This is not needed for normal playback, but is useful for DevTools/manual
/// verification of server state and source-file availability.
#[tauri::command]
pub(crate) async fn backend_get_video_state(
    state: tauri::State<'_, VideoServerHandle>,
) -> Result<String, String> {
    serialize_command_result(&state.current_state())
}

/// Returns the loopback URL template used by MapLibre to request the installed map styles.
#[tauri::command]
pub(crate) async fn backend_get_map_style_url_template(
    state: tauri::State<'_, VideoServerHandle>,
) -> Result<String, String> {
    state.map_style_url_template()
}

/// The installed map styles, in the order the editor lists them.
#[tauri::command]
pub(crate) async fn backend_list_map_styles(
    map_data: tauri::State<'_, MapData>,
) -> Result<MapStyleCatalog, String> {
    Ok(map_data.registry().catalog().clone())
}

/// The map tile cache's current size and limit.
#[tauri::command]
pub(crate) async fn backend_get_map_tile_cache(
    map_data: tauri::State<'_, MapData>,
) -> Result<TileCacheUsage, String> {
    map_data.tiles().usage()
}

/// Saves and applies a new map tile cache limit, evicting down to it.
#[tauri::command]
pub(crate) async fn backend_set_map_tile_cache_limit(
    app: AppHandle,
    map_data: tauri::State<'_, MapData>,
    limit_bytes: u64,
) -> Result<TileCacheUsage, String> {
    let tiles = map_data.tiles().clone();
    let usage = tauri::async_runtime::spawn_blocking(move || tiles.set_limit(limit_bytes))
        .await
        .map_err(|error| error.to_string())??;
    map_cache_settings::persist_tile_cache_limit(&app, limit_bytes)?;
    Ok(usage)
}

/// Deletes every cached map tile.
#[tauri::command]
pub(crate) async fn backend_clear_map_tile_cache(
    map_data: tauri::State<'_, MapData>,
) -> Result<TileCacheUsage, String> {
    let tiles = map_data.tiles().clone();
    tauri::async_runtime::spawn_blocking(move || {
        tiles.clear()?;
        tiles.usage()
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Detects available ffmpeg encoders and hardware acceleration paths.
#[tauri::command]
pub(crate) async fn backend_detect_codecs(app: AppHandle) -> Result<String, String> {
    call_and_serialize(commands::backend_detect_codecs(&runtime_paths::app_paths(
        &app,
    )?))
}

/// Builds elevation widget geometry from config and activity data.
///
/// Returns simplified, projected geometry points for the elevation preview
/// without rendering a Skia surface.
#[tauri::command]
pub(crate) async fn backend_build_elevation_geometry(
    config_json: String,
    parsed_activity_json: String,
) -> Result<String, String> {
    call_and_serialize(
        commands::elevation_geometry::build_elevation_geometry_command(
            &config_json,
            &parsed_activity_json,
        ),
    )
}

/// Builds route widget geometry from config and activity data.
///
/// Returns simplified, projected geometry points for the route preview
/// without rendering a Skia surface.
#[tauri::command]
pub(crate) async fn backend_build_route_geometry(
    config_json: String,
    parsed_activity_json: String,
) -> Result<String, String> {
    call_and_serialize(commands::route_geometry::build_route_geometry_command(
        &config_json,
        &parsed_activity_json,
    ))
}
