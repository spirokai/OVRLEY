//! Sync Doctor's workspace tests: the calculation and the timeline.

use std::sync::Arc;
use ovrley_core::activity::schema::ParsedActivity;
use ovrley_core::media::sync::{Landmark, LandmarkKind, ManualVideoSync};
use crate::features::player::viewport::TimelineMetrics;
use crate::features::sync::detection::LocationEvent;
use crate::features::sync::manual::{self, CandidateStatus};
use crate::features::sync::matching::{CandidateVariant, MatchScope};
use crate::features::toolbar::LeftDrawerTool;
use crate::store::{Dispatcher, Store};
use crate::store::editor::TimelineViewport;
use crate::store::media::{ActivitySummary, ImportedActivity};
use crate::store::services::fakes::{fake_services, Fakes};
use crate::store::videos::tests::store_with;
use crate::video::fixtures::simple;

// --- The calculation --------------------------------------------------------------------------

fn activity(speed: &[Option<f64>]) -> ParsedActivity {
    ParsedActivity {
        sample_elapsed_seconds: (0..speed.len()).map(|index| index as f64).collect(),
        speed: speed.to_vec(),
        heading: speed.iter().map(|_| Some(0.0)).collect(),
        sample_course_points: speed.iter().map(|_| (Some(50.0), Some(14.0))).collect(),
        ..Default::default()
    }
}

fn moving() -> ParsedActivity {
    activity(&[Some(3.0); 5])
}

/// A store with the activity, the clips at their offsets and two stop landmarks on `video-1`.
fn dispatcher(
    activity: ParsedActivity,
    videos: Vec<crate::video::ImportedVideo>,
    offsets: &[(&str, f64)],
) -> (Dispatcher, Fakes) {
    let mut store: Store = store_with(videos, offsets);
    store.theme = Some(crate::store::template::ThemeColors { ice: "#86aaaa".into(), aqua: "#40e0d0".into(), teal: "#005b5b".into(), accent: "#ad5013".into() });
    store.media.activity_summary = Some(ActivitySummary {
        duration_seconds: 100.0,
        ..ActivitySummary::of(&activity)
    });
    store.media.parsed_activity = Some(ImportedActivity {
        activity: Arc::new(activity),
        preview_bytes: Arc::new(Vec::new()),
    });
    store.manual_video_sync = ManualVideoSync {
        video_id: Some("video-1".into()),
        landmarks: vec![
            Landmark::new("video-stop-1".into(), LandmarkKind::Stop, 4.0),
            Landmark::new("video-stop-2".into(), LandmarkKind::Stop, 12.0),
        ],
        turn_threshold_degrees: 90.0,
        ..ManualVideoSync::default()
    };
    let (parts, fakes) = fake_services(serde_json::json!({}));
    let dispatcher = Dispatcher::new(store, parts);
    dispatcher.dispatch(|_, _| {});
    (dispatcher, fakes)
}

fn one_video() -> Vec<crate::video::ImportedVideo> {
    vec![simple("video-1", 30.0, 0)]
}

/// Waits for the workers' results and dispatches them, until no search runs.
fn settle(dispatcher: &Dispatcher, fakes: &Fakes) {
    for _ in 0..400 {
        fakes.ui_post.drain(dispatcher);
        if !dispatcher.with_store(|store| store.manual_video_sync_results.is_calculating()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the search never finished");
}

fn calculate(dispatcher: &Dispatcher, scope: MatchScope) -> Result<(), String> {
    dispatcher
        .dispatch_with_result(move |store, services| super::calculate(store, services, scope, None))
        .unwrap()
}

#[test]
fn keeps_the_location_when_detection_refreshes() {
    let (dispatcher, _) = dispatcher(moving(), one_video(), &[]);
    dispatcher.dispatch(|store, _| manual::set_detected_location(store, 2.0).unwrap());
    dispatcher.with_store(|store| {
        let detection = store.manual_video_sync_detection.as_ref().unwrap();
        assert_eq!(detection.location, Some(LocationEvent { time: 2.0 }));
        assert_eq!(detection.graph_series.speed.len(), 5, "the detection ran");
    });
}

#[test]
fn gates_the_first_search_on_usable_landmark_telemetry() {
    let (dispatcher, _) = dispatcher(activity(&[None; 5]), one_video(), &[]);
    assert!(dispatcher.with_store(|store| store.manual_video_sync_detection.is_some()));
    assert!(!dispatcher.with_store(|store| super::calculation_eligibility(store).can_calculate_all));
    assert!(calculate(&dispatcher, MatchScope::All).is_err());
    dispatcher.with_store(|store| {
        assert_eq!(
            (
                store.manual_video_sync_results.all.has_searched,
                store.manual_video_sync_results.all.status
            ),
            (false, CandidateStatus::Idle)
        );
    });
}

#[test]
fn reruns_the_search_after_a_committed_sensitivity_change() {
    let (dispatcher, fakes) = dispatcher(moving(), one_video(), &[]);
    calculate(&dispatcher, MatchScope::All).unwrap();
    settle(&dispatcher, &fakes);
    let revision = dispatcher.with_store(|store| {
        assert!(store.manual_video_sync_results.all.has_searched);
        store.manual_video_sync_results.all.revision
    });
    dispatcher.dispatch(|store, _| manual::set_speed_threshold(store, 6.0).unwrap());
    assert!(
        dispatcher.with_store(|store| store.manual_video_sync_results.is_calculating()),
        "the commit started the rerun"
    );
    settle(&dispatcher, &fakes);
    dispatcher.with_store(|store| {
        let all = &store.manual_video_sync_results.all;
        assert_eq!(
            (all.revision, all.status, all.has_searched),
            (revision + 1, CandidateStatus::Fresh, true)
        );
    });
}

#[test]
fn drops_a_result_when_a_landmark_changes_while_it_runs() {
    let (dispatcher, fakes) = dispatcher(moving(), one_video(), &[]);
    calculate(&dispatcher, MatchScope::All).unwrap();
    settle(&dispatcher, &fakes);
    let previous =
        dispatcher.with_store(|store| store.manual_video_sync_detection.clone().unwrap());
    calculate(&dispatcher, MatchScope::All).unwrap();
    dispatcher.dispatch(|store, _| manual::move_landmark(store, "video-stop-2", 13.0).unwrap());
    for _ in 0..400 {
        if !fakes.ui_post.posted.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    fakes.ui_post.drain(&dispatcher);
    dispatcher.with_store(|store| {
        assert_eq!(
            store.manual_video_sync_results.all.status,
            CandidateStatus::Stale
        );
        assert!(
            Arc::ptr_eq(
                store.manual_video_sync_detection.as_ref().unwrap(),
                &previous
            ),
            "the dropped result left the detection alone"
        );
    });
}

#[test]
fn stores_and_applies_a_location_only_result() {
    let videos = vec![simple("video-1", 30.0, 0), simple("video-2", 30.0, 1)];
    let (dispatcher, fakes) = dispatcher(moving(), videos, &[("video-1", 0.0), ("video-2", 35.0)]);
    dispatcher.dispatch(|store, _| {
        store.manual_video_sync.landmarks = vec![Landmark::new(
            "video-location".into(),
            LandmarkKind::Location,
            4.0,
        )];
        manual::set_detected_location(store, 12.0).unwrap();
    });
    calculate(&dispatcher, MatchScope::Location).unwrap();
    settle(&dispatcher, &fakes);
    let candidate = dispatcher
        .with_store(|store| store.manual_video_sync_results.location.candidates[0].clone());
    assert_eq!(
        (
            candidate.variant,
            candidate.offset,
            candidate.matched_count,
            candidate.eligible_count
        ),
        (CandidateVariant::LocationOnly, 8.0, 1, 1)
    );
    dispatcher.dispatch(move |store, _| {
        manual::apply_candidate(store, MatchScope::Location, candidate.offset).unwrap();
    });
    dispatcher.with_store(|store| {
        assert_eq!(
            store.video_import.video_edits["video-1"].offset_seconds,
            8.0
        );
        assert_eq!(
            store.video_import.video_edits["video-2"].offset_seconds,
            43.0
        );
        assert_eq!(
            store.history.past.len(),
            1,
            "applying a candidate is one undo step"
        );
    });
}

#[test]
fn reports_no_video_until_videos_are_imported() {
    let (dispatcher, _) = dispatcher(moving(), one_video(), &[]);
    dispatcher.dispatch(|store, _| crate::store::videos::clear_imported_videos(store));
    let eligibility = dispatcher.with_store(super::calculation_eligibility);
    assert_eq!(
        (
            eligibility.can_calculate_all,
            eligibility.can_calculate_location
        ),
        (false, false)
    );
    assert_eq!(
        eligibility.all_explanation.as_deref(),
        Some("A video is required for Landmark Sync")
    );
}

// --- The video that holds the sync -------------------------------------------------------------

/// Two 30 s videos, `video-1` at 0 holding two landmarks and `video-2` at 40.
fn two_videos() -> Dispatcher {
    use crate::video::fixtures::{video, TestVideo};
    let videos = vec![
        video(TestVideo {
            id: "video-1",
            path: "/videos/first.mp4",
            duration_seconds: 30.0,
            import_order: 0,
            ..TestVideo::default()
        }),
        video(TestVideo {
            id: "video-2",
            path: "/videos/second.mp4",
            duration_seconds: 30.0,
            import_order: 1,
            ..TestVideo::default()
        }),
    ];
    dispatcher(moving(), videos, &[("video-1", 0.0), ("video-2", 40.0)]).0
}

#[test]
fn marking_acts_on_the_selected_video_else_the_one_at_the_playhead() {
    use crate::store::videos::{select_clip, ClipLane, SelectedClip};
    let dispatcher = two_videos();
    dispatcher.dispatch(|store, _| manual::clear_landmarks(store));
    dispatcher.dispatch(|store, _| store.editor.selected_second = 45.0);
    assert_eq!(
        dispatcher
            .with_store(|store| super::work_clip(store).map(|clip| clip.id().to_string()))
            .as_deref(),
        Some("video-2")
    );
    dispatcher.dispatch(|store, _| {
        select_clip(
            store,
            Some(SelectedClip {
                lane: ClipLane::Video("video-1".into()),
                segment_key: None,
            }),
        )
        .unwrap()
    });
    let marks = dispatcher.with_store(super::mark_controls);
    assert_eq!(
        (marks.can_mark, marks.mark_disabled_reason.as_deref()),
        (
            false,
            Some("Move the playhead inside the video to mark a landmark")
        ),
        "the selected video, even with the playhead elsewhere"
    );
    dispatcher.dispatch(|store, _| select_clip(store, None).unwrap());
    dispatcher.dispatch(|store, _| {
        super::add_landmark_at_playhead(store, LandmarkKind::Stop).unwrap();
    });
    dispatcher.with_store(|store| {
        assert_eq!(
            store.manual_video_sync.video_id.as_deref(),
            Some("video-2"),
            "the first landmark claims the video at the playhead"
        );
        assert_eq!(store.manual_video_sync.landmarks[0].video_second(), 5.0);
    });
}

#[test]
fn another_video_offers_to_clear_the_landmarks_or_go_to_the_video_that_holds_them() {
    let dispatcher = two_videos();
    dispatcher.dispatch(|store, _| store.editor.selected_second = 45.0);
    dispatcher.with_store(|store| {
        assert_eq!(
            super::held_by_other_video(store).as_deref(),
            Some("first.mp4")
        );
        assert_eq!(
            super::drawer_view(store).held_by_other_video.as_deref(),
            Some("first.mp4")
        );
        let marks = super::mark_controls(store);
        assert_eq!((marks.can_mark, marks.can_mark_location), (false, false));
        assert_eq!(
            marks.mark_disabled_reason.as_deref(),
            Some("Landmarks are marked in first.mp4")
        );
        assert_eq!(marks.location_disabled_reason, marks.mark_disabled_reason);
    });
    dispatcher.dispatch(|store, _| {
        assert_eq!(
            super::add_landmark_at_playhead(store, LandmarkKind::Stop).unwrap_err(),
            "Landmarks are marked in first.mp4"
        )
    });
    dispatcher.dispatch(|store, _| super::show_sync_video(store).unwrap());
    dispatcher.with_store(|store| {
        assert_eq!(
            store.editor.selected_second, 0.0,
            "the playhead goes to the start of the video that holds the sync"
        );
        assert_eq!(super::held_by_other_video(store), None);
        assert!(super::mark_controls(store).can_mark);
    });
    dispatcher.dispatch(|store, _| store.editor.selected_second = 45.0);
    dispatcher.dispatch(|store, _| crate::store::videos::select_clip(store, None).unwrap());
    dispatcher.dispatch(|store, _| manual::clear_landmarks(store));
    dispatcher.with_store(|store| {
        assert_eq!(
            super::held_by_other_video(store),
            None,
            "cleared, no video holds the sync"
        );
        assert!(super::mark_controls(store).can_mark);
    });
}

// --- The timeline -----------------------------------------------------------------------------

/// A 20 s activity, a 20 s video at offset 2 with a stop at its third second, Sync Doctor open, the
/// timeline 400 px wide showing 0 to `view_end`.
fn timeline_store(landmark: Landmark, view_end: f64) -> Dispatcher {
    let (dispatcher, _) = dispatcher(
        moving(),
        vec![simple("video-1", 20.0, 0)],
        &[("video-1", 2.0)],
    );
    dispatcher.dispatch(move |store, _| {
        store
            .media
            .activity_summary
            .as_mut()
            .unwrap()
            .duration_seconds = 20.0;
        store.manual_video_sync.landmarks = vec![landmark];
        store
            .layout
            .select_left_drawer_tool(LeftDrawerTool::VideoSync);
        store.player.viewport.metrics = TimelineMetrics {
            width_px: 400.0,
            ..TimelineMetrics::default()
        };
    });
    dispatcher.dispatch(move |store, _| {
        store.editor.timeline_viewport = TimelineViewport {
            view_start: 0.0,
            view_end,
        }
    });
    dispatcher
}

fn stop_at(second: f64) -> Landmark {
    Landmark::new("mark-1".into(), LandmarkKind::Stop, second)
}

#[test]
fn builds_both_graph_paths() {
    let detection = super::detection::Detection {
        graph_series: super::detection::GraphSeries {
            speed: vec![
                super::detection::GraphPoint {
                    time: 0.0,
                    value: Some(1.0),
                },
                super::detection::GraphPoint {
                    time: 10.0,
                    value: Some(2.0),
                },
            ],
            turning: vec![
                super::detection::GraphPoint {
                    time: 0.0,
                    value: Some(0.0),
                },
                super::detection::GraphPoint {
                    time: 10.0,
                    value: Some(30.0),
                },
            ],
        },
        ..super::detection::Detection::default()
    };
    let graph = super::timeline::graph_view(
        Some(&detection),
        TimelineViewport {
            view_start: 0.0,
            view_end: 20.0,
        },
        400.0,
        64.0,
    );
    assert!(!graph.speed_path.is_empty() && !graph.turning_path.is_empty());
}

#[test]
fn a_handle_drag_commits_one_video_local_move_and_keeps_the_offset() {
    let dispatcher = timeline_store(stop_at(3.0), 20.0);
    let left = dispatcher.with_store(|store| super::timeline::landmark_models(store)[0].left);
    assert_eq!(left, 100.0, "timeline second 5");
    dispatcher.dispatch(|store, _| super::timeline::landmark_down(store, "mark-1"));
    dispatcher.dispatch(|store, _| super::timeline::landmark_move(store, 200.0));
    dispatcher.with_store(|store| {
        assert_eq!(
            store.manual_video_sync.landmarks[0].video_second(),
            3.0,
            "the move is a preview"
        );
    });
    dispatcher.dispatch(|store, _| super::timeline::landmark_up(store, true).unwrap());
    dispatcher.with_store(|store| {
        assert_eq!(store.manual_video_sync.landmarks[0].video_second(), 8.0);
        assert_eq!(
            store.video_import.video_edits["video-1"].offset_seconds,
            2.0
        );
    });
}

#[test]
fn a_press_without_a_move_scrubs_to_the_landmark() {
    let dispatcher = timeline_store(stop_at(3.0), 20.0);
    dispatcher.dispatch(|store, _| super::timeline::landmark_down(store, "mark-1"));
    dispatcher.dispatch(|store, _| super::timeline::landmark_up(store, true).unwrap());
    dispatcher.with_store(|store| assert_eq!(store.editor.selected_second, 5.0));
}

#[test]
fn the_displayed_offset_moves_the_handles_without_committing() {
    let dispatcher = timeline_store(stop_at(3.0), 20.0);
    dispatcher.dispatch(|store, _| {
        store.video_import.video_drag_preview =
            Some(crate::video::collection::VideoDragPreview {
                video_id: None,
                delta_seconds: 3.0,
            });
    });
    dispatcher.with_store(|store| {
        assert_eq!(
            super::timeline::landmark_models(store)[0].left,
            160.0,
            "timeline second 8"
        );
        assert_eq!(store.manual_video_sync.landmarks[0].video_second(), 3.0);
    });
}

#[test]
fn off_view_landmarks_clamp_to_an_inert_edge_marker() {
    let dispatcher = timeline_store(
        Landmark::new("late".into(), LandmarkKind::RightTurn, 15.0),
        10.0,
    );
    let model = dispatcher.with_store(|store| super::timeline::landmark_models(store)[0].clone());
    assert_eq!(
        (model.clamped, model.interactive, model.left),
        (true, false, 400.0)
    );
}

// --- Auto-sync and Sync all videos ------------------------------------------------------------

#[test]
fn auto_sync_replaces_the_selected_clip_and_sync_all_every_clip_even_ones_placed_by_hand() {
    use crate::store::videos::{select_clip, set_video_offset, sync_all_videos, ClipLane, SelectedClip};
    use crate::video::fixtures::{video, TestVideo};
    use ovrley_core::media::edits::OffsetSource;
    let timed = |id: &'static str, creation_time: &str| {
        let mut clip = video(TestVideo { id, duration_seconds: 60.0, ..TestVideo::default() });
        clip.creation_time = Some(creation_time.into());
        clip.time_source = Some("ffprobe".into());
        clip
    };
    let videos = vec![timed("video-1", "2026-07-18T08:00:00Z"), timed("video-2", "2026-07-18T08:10:00Z")];
    let (dispatcher, _) = dispatcher(moving(), videos, &[]);
    dispatcher.dispatch(|store, _| {
        let summary = store.media.activity_summary.as_mut().unwrap();
        summary.sync_time = Some("2026-07-18T08:00:00Z".into());
        summary.end_time = Some("2026-07-18T09:00:00Z".into());
        summary.timezone = Some("Europe/Prague".into());
        set_video_offset(store, "video-1", 500.0, false).unwrap();
        set_video_offset(store, "video-2", 900.0, false).unwrap();
    });
    let placement = |dispatcher: &Dispatcher, id: &'static str| {
        dispatcher.with_store(move |store| {
            let edits = &store.video_import.video_edits[id];
            (edits.offset_seconds, edits.offset_source)
        })
    };
    dispatcher.dispatch(|store, _| {
        select_clip(store, Some(SelectedClip { lane: ClipLane::Video("video-2".into()), segment_key: None })).unwrap()
    });
    dispatcher.dispatch(|store, _| super::auto_sync(store).unwrap());
    assert_eq!(placement(&dispatcher, "video-2"), (600.0, OffsetSource::Auto), "the selected clip goes to its recording time");
    assert_eq!(placement(&dispatcher, "video-1"), (500.0, OffsetSource::Manual), "the other clip stays");
    dispatcher.dispatch(|store, _| sync_all_videos(store).unwrap());
    assert_eq!(placement(&dispatcher, "video-1"), (0.0, OffsetSource::Auto));
    dispatcher.dispatch(|store, _| {
        select_clip(store, None).unwrap();
        store.editor.selected_second = 200.0;
    });
    assert!(dispatcher.with_store(|store| super::work_clip(store).is_none()));
    dispatcher.dispatch(|store, _| assert!(super::auto_sync(store).is_err(), "nothing to sync without a clip"));
}

// --- The screens ------------------------------------------------------------------------------

#[test]
fn the_screens_stack_where_that_fits_them_larger() {
    use crate::features::canvas::viewport::ViewportMetrics;
    use crate::features::sync::{screens_layout, ScreensLayout};
    let editor = |editor_width, editor_height| ViewportMetrics { editor_width, editor_height, ..Default::default() };
    let landscape = (3840.0, 2160.0);
    assert_eq!(screens_layout(&editor(2000.0, 900.0), landscape), ScreensLayout::Row);
    assert_eq!(screens_layout(&editor(1030.0, 900.0), landscape), ScreensLayout::Column);
    assert_eq!(screens_layout(&editor(1030.0, 900.0), (2160.0, 3840.0)), ScreensLayout::Row, "portrait video stays side by side");
    assert_eq!(screens_layout(&editor(4000.0, 4000.0), (100.0, 100.0)), ScreensLayout::Row, "both at full size keep the row");
    assert_eq!(ScreensLayout::Column.size(landscape), (3840.0, 2160.0 * 2.0 + 16.0));
}
