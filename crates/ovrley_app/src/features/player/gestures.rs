//! Timeline gestures: scrubbing on the axis, dragging the playhead, panning on the lane background,
//! and the clip, cut and trim drags.
//!
//! Slint reports each press, move and release with its x in timeline coordinates; the gesture state
//! lives here. A pressed `TouchArea` keeps the pointer, which stands in for pointer capture.

use ovrley_core::activity::trim::ActivityTrim;
use ovrley_core::media::edits::{Cut, FIRST_SEGMENT_KEY, SegmentEdits};
use crate::activity::{trim_activity_edge, ActivityWindow, TrimEdge};
use crate::features::player::lanes::{EDGE_END, EDGE_START};
use crate::features::player::playback::{commit_scrub, player_timing, scrub_to};
use crate::features::player::viewport::pan_by;
use crate::store::Store;
use crate::store::videos::{ClipLane, SelectedClip};
use crate::video::Clip;
use crate::video::edits::segment_before_cut;
use crate::video::segments::TrimSide;

/// A cut or trim drag starts after 3 px; a press that does not move is a click.
pub const DRAG_THRESHOLD_PX: f64 = 3.0;

/// An edge handle of the activity lane follows the pointer, and the
/// trim is committed once, on release.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrimDrag {
    pub edge: TrimEdge,
    start_x: f64,
    start_second: f64,
    /// The trim when the drag started, which each move edits.
    base: Option<ActivityTrim>,
    /// The displayed trim (the draft) once the drag moved.
    pub draft: Option<Option<ActivityTrim>>,
    pub guideline_second: Option<f64>,
}

fn activity_duration(store: &Store) -> f64 {
    store.media.activity_summary.as_ref().map_or(0.0, |summary| summary.duration_seconds)
}

/// A clip's edges others snap to: its ends and every cut, trims included.
fn clip_snap_edges(clip: &Clip) -> impl Iterator<Item = f64> + '_ {
    let offset = clip.offset_seconds();
    [offset, clip.end_second()].into_iter().chain(clip.cuts().iter().map(move |cut| offset + clip.fps().frames_to_seconds(cut.frame)))
}

/// The activity's ends and, when it is trimmed, its trim's.
fn activity_snap_edges(store: &Store) -> Vec<f64> {
    let Some(summary) = store.media.activity_summary.as_ref() else { return Vec::new() };
    let window = ActivityWindow::new(summary.duration_seconds, store.media.activity_trim);
    let mut edges = vec![0.0, summary.duration_seconds];
    if window.is_trimmed {
        edges.extend([window.start_second, window.end_second]);
    }
    edges
}

/// The surface a timeline gesture started on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceGesture {
    /// The axis: press and drag scrub, release commits.
    Scrub,
    /// The playhead's handle: as the axis.
    Playhead,
    /// The lane background: dragging pans.
    Pan,
}

/// A running timeline gesture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TimelineGesture {
    Scrub,
    Playhead,
    Pan { last_x: f64 },
}

/// A timeline x as a second on the timeline.
pub fn pointer_to_second(store: &Store, x: f64) -> f64 {
    let timing = player_timing(store);
    let view = store.editor.timeline_viewport;
    let span = view.view_end - view.view_start;
    let width = store.player.viewport.metrics.width_px;
    if span <= 0.0 || width <= 0.0 {
        return timing.timeline_minimum.min(timing.total_duration);
    }
    (view.view_start + x / width * span).max(timing.timeline_minimum).min(timing.total_duration)
}

/// A pixel delta as seconds at the current zoom.
pub fn view_px_to_seconds(store: &Store, delta_px: f64) -> f64 {
    let view = store.editor.timeline_viewport;
    let span = view.view_end - view.view_start;
    let width = store.player.viewport.metrics.width_px;
    if span <= 0.0 || width <= 0.0 {
        return 0.0;
    }
    delta_px / width * span
}

/// A primary press on a timeline surface.
pub fn surface_down(store: &mut Store, surface: SurfaceGesture, x: f64) {
    store.player.surface_gesture = Some(match surface {
        SurfaceGesture::Scrub => TimelineGesture::Scrub,
        SurfaceGesture::Playhead => TimelineGesture::Playhead,
        SurfaceGesture::Pan => TimelineGesture::Pan { last_x: x },
    });
    if surface != SurfaceGesture::Pan {
        let second = pointer_to_second(store, x);
        scrub_to(store, second);
    }
}

/// The pointer moved while a surface gesture runs.
pub fn surface_move(store: &mut Store, x: f64) {
    match store.player.surface_gesture {
        Some(TimelineGesture::Scrub | TimelineGesture::Playhead) => {
            let second = pointer_to_second(store, x);
            scrub_to(store, second);
        }
        Some(TimelineGesture::Pan { last_x }) => {
            let delta = view_px_to_seconds(store, last_x - x);
            if delta == 0.0 {
                return;
            }
            store.player.surface_gesture = Some(TimelineGesture::Pan { last_x: x });
            pan_by(store, delta);
        }
        None => {}
    }
}

/// The release: a scrub commits.
pub fn surface_up(store: &mut Store, x: f64) {
    if let Some(TimelineGesture::Scrub | TimelineGesture::Playhead) = store.player.surface_gesture.take() {
        let second = pointer_to_second(store, x);
        commit_scrub(store, second);
    }
}

/// The gesture was cancelled (the window lost focus): it ends without a commit, leaving the last
/// scrubbed second.
pub fn surface_cancel(store: &mut Store) {
    store.player.surface_gesture = None;
    store.player.trim_drag = None;
    store.player.cut_drag = None;
    clip_cancel(store);
}

const AUTO_SCROLL_EDGE_RATIO: f64 = 0.15;
const AUTO_SCROLL_MIN_ZOOM_SCALE: f64 = 0.1;
const AUTO_SCROLL_MAX_VIEW_SPANS_PER_SECOND: f64 = 0.75;
const AUTO_SCROLL_MAX_FRAME_SECONDS: f64 = 0.05;

/// Which clips move for a lane and which edges they snap to. A video lane
/// moves its clip; the activity lane moves every clip the other way, as the activity stays at 0.
#[derive(Clone, Debug, PartialEq)]
pub struct LaneMovement {
    pub video_id: Option<String>,
    pub direction: f64,
    /// The moving clips' committed offsets and durations.
    pub moving: Vec<(f64, f64)>,
    /// The moving clips' committed snap edges (`clip_snap_edges`).
    pub moving_edges: Vec<f64>,
    pub fixed_edges: Vec<f64>,
}

pub fn lane_movement(store: &Store, lane: &ClipLane) -> LaneMovement {
    let clips = &store.player.timeline.timeline().committed.clips;
    let activity_edges = activity_snap_edges(store);
    let video_id = lane.video_id();
    let (moving, fixed): (Vec<&Clip>, Vec<&Clip>) = clips.iter().partition(|clip| video_id.is_none_or(|id| id == clip.id()));
    let fixed_edges = match video_id {
        None => activity_edges,
        Some(_) => activity_edges.into_iter().chain(fixed.iter().flat_map(|clip| clip_snap_edges(clip))).collect(),
    };
    LaneMovement {
        video_id: video_id.map(str::to_string),
        direction: if video_id.is_some() { 1.0 } else { -1.0 },
        moving: moving.iter().map(|clip| (clip.offset_seconds(), clip.duration_seconds())).collect(),
        moving_edges: moving.iter().flat_map(|clip| clip_snap_edges(clip)).collect(),
        fixed_edges,
    }
}

/// A clip drag.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipDrag {
    pub movement: LaneMovement,
    initial_delta: f64,
    current_delta: f64,
    desired_delta: f64,
    start_x: f64,
    pointer_x: f64,
    pub guideline_second: Option<f64>,
    /// When the auto-scroll last stepped.
    last_scroll: Option<std::time::Instant>,
}

/// One clip snaps its start to its own frames, a shared shift snaps the earliest
/// clip's; an edge snapped onto another edge commits exactly, so touching clips stay touching.
fn commit_shift(store: &mut Store, movement: &LaneMovement, delta: f64, snapped: bool) {
    use crate::store::videos::{set_video_offset, shift_video_offsets};
    let clips = &store.player.timeline.timeline().committed.clips;
    let place = |offset: f64, video_id: &str| {
        let target = offset + delta;
        if snapped {
            return target;
        }
        clips.iter().find(|clip| clip.id() == video_id).map_or(target, |clip| clip.fps().frames_to_seconds(clip.fps().seconds_to_frames(target)))
    };
    if let Some(video_id) = &movement.video_id {
        let Some((offset, _)) = movement.moving.first() else { return };
        let next = place(*offset, video_id);
        let _ = set_video_offset(store, video_id, next, false);
    } else {
        let Some(earliest) = clips.iter().min_by(|left, right| left.offset_seconds().total_cmp(&right.offset_seconds())) else { return };
        let (offset, id) = (earliest.offset_seconds(), earliest.id().to_string());
        let shift = place(offset, &id) - offset;
        let _ = shift_video_offsets(store, shift, false);
    }
}

fn shifted_minimum(store: &Store, movement: &LaneMovement, delta: f64) -> f64 {
    let clips = &store.player.timeline.timeline().committed.clips;
    let starts = clips.iter().map(|clip| clip.offset_seconds() + if movement.video_id.as_deref().is_none_or(|id| id == clip.id()) { delta } else { 0.0 });
    starts.fold(0.0_f64, f64::min)
}

/// The drag at a pointer x, snapped, kept after the viewport start.
fn update_clip_drag(store: &mut Store) {
    use crate::store::videos::set_video_drag_preview;
    let Some(mut drag) = store.player.clip_drag.clone() else { return };
    let view = store.editor.timeline_viewport;
    let width = store.player.viewport.metrics.width_px;
    let delta = view_px_to_seconds(store, drag.pointer_x - drag.start_x);
    let snap = super::lanes::snap_clip_delta(drag.initial_delta + drag.movement.direction * delta, &drag.movement.moving_edges, &drag.movement.fixed_edges, view, width, super::lanes::SNAP_THRESHOLD_PX);
    drag.desired_delta = snap.delta;
    let next = match (&drag.movement.video_id, drag.movement.moving.first()) {
        (Some(_), Some((offset, _))) => snap.delta.max(view.view_start - offset),
        _ => snap.delta,
    };
    let guideline = if next == snap.delta { snap.guideline_second } else { None };
    let changed = next != drag.current_delta || guideline != drag.guideline_second;
    drag.current_delta = next;
    drag.guideline_second = guideline;
    let preview = crate::video::collection::VideoDragPreview { video_id: drag.movement.video_id.clone(), delta_seconds: next };
    store.player.clip_drag = Some(drag);
    if changed {
        let _ = set_video_drag_preview(store, Some(preview));
    }
}

/// A primary press on a clip with videos: selects it, and starts dragging it at once.
fn clip_drag_down(store: &mut Store, lane: &ClipLane, x: f64) {
    use crate::store::videos::set_video_drag_preview;
    let movement = lane_movement(store, lane);
    let preview = crate::video::collection::VideoDragPreview { video_id: movement.video_id.clone(), delta_seconds: 0.0 };
    let _ = set_video_drag_preview(store, Some(preview));
    store.player.clip_drag = Some(ClipDrag { movement, initial_delta: 0.0, current_delta: 0.0, desired_delta: 0.0, start_x: x, pointer_x: x, guideline_second: None, last_scroll: None });
}

/// The pointer moved during a clip drag.
pub fn clip_move(store: &mut Store, x: f64) {
    if let Some(drag) = store.player.clip_drag.as_mut() {
        drag.pointer_x = x;
        update_clip_drag(store);
    } else {
        surface_move(store, x);
    }
}

/// The release commits one offset (one undo step).
pub fn clip_up(store: &mut Store, x: f64) {
    use crate::store::videos::set_video_drag_preview;
    let Some(drag) = store.player.clip_drag.take() else {
        surface_up(store, x);
        return;
    };
    let view = store.editor.timeline_viewport;
    let width = store.player.viewport.metrics.width_px;
    let snap = super::lanes::snap_clip_delta(drag.current_delta, &drag.movement.moving_edges, &drag.movement.fixed_edges, view, width, super::lanes::SNAP_THRESHOLD_PX);
    commit_shift(store, &drag.movement, snap.delta, snap.guideline_second.is_some());
    let _ = set_video_drag_preview(store, None);
}

/// A cancelled clip drag commits nothing.
fn clip_cancel(store: &mut Store) {
    if store.player.clip_drag.take().is_some() {
        let _ = crate::store::videos::set_video_drag_preview(store, None);
    }
}

/// The pointer's auto-scroll target: in the outer 15% of the
/// timeline, at up to 0.75 view spans per second scaled by zoom and depth.
fn auto_scroll_second(store: &Store, pointer_x: f64, elapsed: f64) -> Option<f64> {
    let width = store.player.viewport.metrics.width_px;
    if width <= 0.0 {
        return None;
    }
    let edge = width * AUTO_SCROLL_EDGE_RATIO;
    if pointer_x >= edge && pointer_x <= width - edge {
        return None;
    }
    let view = store.editor.timeline_viewport;
    let timing = player_timing(store);
    let span = view.view_end - view.view_start;
    let zoom_scale = AUTO_SCROLL_MIN_ZOOM_SCALE.max((span / (timing.total_duration - timing.timeline_minimum)).min(1.0));
    let left = pointer_x < edge;
    let intensity = (if left { edge - pointer_x } else { pointer_x - (width - edge) } / edge).min(1.0);
    let direction = if left { -1.0 } else { 1.0 };
    let edge_second = if left { view.view_start + span * AUTO_SCROLL_EDGE_RATIO } else { view.view_end - span * AUTO_SCROLL_EDGE_RATIO };
    Some(edge_second + direction * span * AUTO_SCROLL_MAX_VIEW_SPANS_PER_SECOND * zoom_scale * intensity * elapsed)
}

/// One auto-scroll step while a clip drag sits in an edge zone; `ovrley_ui` calls it from a timer.
/// Returns whether to keep scrolling.
pub fn clip_drag_auto_scroll(store: &mut Store, now: std::time::Instant) -> bool {
    let Some(drag) = store.player.clip_drag.clone() else { return false };
    let elapsed = drag.last_scroll.map_or(1.0 / 60.0, |last| now.saturating_duration_since(last).as_secs_f64().min(AUTO_SCROLL_MAX_FRAME_SECONDS));
    let Some(target) = auto_scroll_second(store, drag.pointer_x, elapsed) else {
        if let Some(drag) = store.player.clip_drag.as_mut() {
            drag.last_scroll = None;
        }
        return false;
    };
    let minimum = shifted_minimum(store, &drag.movement, drag.desired_delta);
    let Some(delta_start) = super::viewport::follow_second(store, target, minimum) else { return false };
    if let Some(drag) = store.player.clip_drag.as_mut() {
        drag.last_scroll = Some(now);
        drag.initial_delta += drag.movement.direction * delta_start;
    }
    update_clip_drag(store);
    true
}

/// Whether a clip drag sits in an edge zone, so the auto-scroll timer runs.
pub fn clip_drag_in_edge_zone(store: &Store) -> bool {
    store.player.clip_drag.as_ref().is_some_and(|drag| auto_scroll_second(store, drag.pointer_x, 0.0).is_some())
}

/// A transient shift of one lane, committed once.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipNudge {
    pub lane: ClipLane,
    movement: LaneMovement,
    delta_seconds: f64,
}

pub fn nudge_lane(store: &mut Store, lane: ClipLane, delta_seconds: f64) {
    use crate::store::videos::set_video_drag_preview;
    if store.player.timeline.timeline().committed.clips.is_empty() {
        return;
    }
    let mut nudge = match store.player.clip_nudge.take() {
        Some(nudge) if nudge.lane == lane => nudge,
        _ => ClipNudge { movement: lane_movement(store, &lane), lane, delta_seconds: 0.0 },
    };
    nudge.delta_seconds += nudge.movement.direction * delta_seconds;
    let preview = crate::video::collection::VideoDragPreview { video_id: nudge.movement.video_id.clone(), delta_seconds: nudge.delta_seconds };
    store.player.clip_nudge = Some(nudge);
    let _ = set_video_drag_preview(store, Some(preview));
}

/// On key release or focus loss.
pub fn commit_nudge(store: &mut Store) {
    let Some(nudge) = store.player.clip_nudge.take() else { return };
    commit_shift(store, &nudge.movement, nudge.delta_seconds, false);
    let _ = crate::store::videos::set_video_drag_preview(store, None);
}

// --- Cut drags --------------------------------------------------------------------------------

/// Which end an edge cut trims; `None` for a real cut.
pub fn edge_cut_side(cut_id: &str) -> Option<TrimSide> {
    match cut_id {
        EDGE_START => Some(TrimSide::Start),
        EDGE_END => Some(TrimSide::End),
        _ => None,
    }
}

/// The segment a pressed cut belongs to: the part an edge cut trims into, or the
/// part before a cut.
pub fn segment_of_cut(clip: &Clip, cut_id: &str) -> Result<String, String> {
    match edge_cut_side(cut_id) {
        Some(TrimSide::Start) => Ok(FIRST_SEGMENT_KEY.into()),
        Some(TrimSide::End) => Ok(clip.cuts().last().map_or(FIRST_SEGMENT_KEY.to_string(), |cut| cut.id.clone())),
        None => segment_before_cut(&clip.edits, cut_id),
    }
}

/// A dragged cut at its draft frame.
#[derive(Clone, Debug, PartialEq)]
pub struct CutDraft {
    pub video_id: String,
    pub cut_id: String,
    pub frame: i64,
}

/// A dragged start edge cut hands a selected first segment to the part
/// it now starts.
pub fn apply_cut_draft_to_selection(selection: Option<&SelectedClip>, draft: Option<&CutDraft>) -> Option<SelectedClip> {
    let selection = selection?.clone();
    let Some(draft) = draft.filter(|draft| edge_cut_side(&draft.cut_id) == Some(TrimSide::Start)) else { return Some(selection) };
    if selection.lane.video_id() != Some(draft.video_id.as_str()) || selection.segment_key.as_deref() != Some(FIRST_SEGMENT_KEY) {
        return Some(selection);
    }
    Some(SelectedClip { lane: selection.lane, segment_key: Some(draft.cut_id.clone()) })
}

fn cut_bounds(clip: &Clip, cut_id: &str) -> (i64, i64) {
    let cuts = clip.cuts();
    let index = cuts.iter().position(|cut| cut.id == cut_id).expect("a dragged cut is one of its clip's");
    (if index == 0 { 0 } else { cuts[index - 1].frame }, cuts.get(index + 1).map_or(clip.frame_count(), |cut| cut.frame))
}

/// A cut dropped on its neighbour or the clip's end removes the part it
/// closes up; the part on its other side is kept.
pub fn segment_kept_by_dropped_cut(clip: &Clip, cut_id: &str, frame: i64) -> Option<String> {
    if edge_cut_side(cut_id).is_some() {
        return None;
    }
    let (lower, upper) = cut_bounds(clip, cut_id);
    if frame <= lower {
        return Some(cut_id.to_string());
    }
    if frame >= upper {
        return segment_before_cut(&clip.edits, cut_id).ok();
    }
    None
}

/// The clip's ends, its other cuts (not for an edge cut), the other clips' ends and cuts, and
/// the activity's edges (`activity_snap_edges`).
pub fn cut_snap_edges(clip: &Clip, cut_id: &str, clips: &[Clip], activity_edges: &[f64]) -> Vec<f64> {
    let mut edges = vec![clip.offset_seconds(), clip.end_second()];
    if edge_cut_side(cut_id).is_none() {
        edges.extend(clip.cuts().iter().filter(|cut| cut.id != cut_id).map(|cut| clip.offset_seconds() + clip.fps().frames_to_seconds(cut.frame)));
    }
    edges.extend(clips.iter().filter(|other| other.id() != clip.id()).flat_map(clip_snap_edges));
    edges.extend_from_slice(activity_edges);
    edges
}

/// A cut stays between its neighbours and may reach them; an edge cut stops before
/// the nearest cut, and back past its edge it trims nothing (`None`).
pub fn clamp_cut_frame(clip: &Clip, cut_id: &str, frame: i64) -> Option<i64> {
    if let Some(side) = edge_cut_side(cut_id) {
        let cuts: Vec<&Cut> = clip.cuts().iter().filter(|cut| cut.id != cut_id).collect();
        match side {
            TrimSide::Start => (frame > 0).then(|| frame.min(cuts.first().map_or(clip.frame_count(), |cut| cut.frame) - 1)),
            TrimSide::End => (frame < clip.frame_count()).then(|| frame.max(cuts.last().map_or(0, |cut| cut.frame) + 1)),
        }
    } else {
        let (lower, upper) = cut_bounds(clip, cut_id);
        Some(frame.clamp(lower, upper))
    }
}

/// The clips with a dragged cut at its draft frame; a dragged edge cut shows as a
/// cut with the outer part excluded.
pub fn apply_cut_draft(clips: &[Clip], draft: Option<&CutDraft>) -> Vec<Clip> {
    let Some(draft) = draft else { return clips.to_vec() };
    clips
        .iter()
        .map(|clip| {
            if clip.id() != draft.video_id {
                return clip.clone();
            }
            let mut shown = clip.clone();
            let edits = &mut shown.edits;
            match edge_cut_side(&draft.cut_id) {
                Some(TrimSide::Start) => {
                    let first = edits.segments[FIRST_SEGMENT_KEY];
                    edits.cuts.insert(0, Cut { id: draft.cut_id.clone(), frame: draft.frame });
                    edits.segments.insert(FIRST_SEGMENT_KEY.into(), SegmentEdits { excluded: true, transition_in: None, ..first });
                    edits.segments.insert(draft.cut_id.clone(), first);
                }
                Some(TrimSide::End) => {
                    let last_key = clip.cuts().last().map_or(FIRST_SEGMENT_KEY.to_string(), |cut| cut.id.clone());
                    let last = edits.segments[&last_key];
                    edits.cuts.push(Cut { id: draft.cut_id.clone(), frame: draft.frame });
                    edits.segments.insert(draft.cut_id.clone(), SegmentEdits { excluded: true, transition_in: None, ..last });
                }
                None => {
                    if let Some(cut) = edits.cuts.iter_mut().find(|cut| cut.id == draft.cut_id) {
                        cut.frame = draft.frame;
                    }
                }
            }
            shown
        })
        .collect()
}

/// The cut follows the pointer frame by frame after 3 px and commits once.
#[derive(Clone, Debug, PartialEq)]
pub struct CutDrag {
    pub video_id: String,
    pub cut_id: String,
    start_x: f64,
    start_frame: i64,
    frame: i64,
    pub guideline_second: Option<f64>,
    moving: bool,
}

impl CutDrag {
    /// The draft to show, once the drag moved.
    pub fn draft(&self) -> Option<CutDraft> {
        self.moving.then(|| CutDraft { video_id: self.video_id.clone(), cut_id: self.cut_id.clone(), frame: self.frame })
    }
}

fn committed_clip<'a>(store: &'a Store, video_id: &str) -> Option<&'a Clip> {
    store.player.timeline.timeline().displayed.clips.iter().find(|clip| clip.id() == video_id)
}

/// A press on a cut marker: keeps its clip selected, or selects the pressed cut's segment.
pub fn cut_down(store: &mut Store, video_id: &str, cut_id: &str, x: f64) {
    use crate::store::videos::select_clip;
    let Some(clip) = committed_clip(store, video_id) else { return };
    let start_frame = match edge_cut_side(cut_id) {
        Some(TrimSide::Start) => 0,
        Some(TrimSide::End) => clip.frame_count(),
        None => match clip.cuts().iter().find(|cut| cut.id == cut_id) {
            Some(cut) => cut.frame,
            None => return,
        },
    };
    let lane = ClipLane::Video(video_id.to_string());
    if store.video_import.selected_clip.as_ref().map(|selection| &selection.lane) != Some(&lane) {
        if let Ok(segment_key) = segment_of_cut(clip, cut_id) {
            let _ = select_clip(store, Some(SelectedClip { lane, segment_key: Some(segment_key) }));
        }
    }
    store.player.cut_drag = Some(CutDrag { video_id: video_id.into(), cut_id: cut_id.into(), start_x: x, start_frame, frame: start_frame, guideline_second: None, moving: false });
}

/// The pointer moved over a pressed cut marker.
pub fn cut_move(store: &mut Store, x: f64) {
    let Some(mut drag) = store.player.cut_drag.clone() else { return };
    let delta_px = x - drag.start_x;
    if !drag.moving && delta_px.abs() < DRAG_THRESHOLD_PX {
        return;
    }
    drag.moving = true;
    let displayed = &store.player.timeline.timeline().displayed.clips;
    let Some(clip) = displayed.iter().find(|clip| clip.id() == drag.video_id) else { return };
    let start_second = clip.fps().frames_to_seconds(drag.start_frame);
    let activity = activity_snap_edges(store);
    let snap = super::lanes::snap_clip_delta(
        view_px_to_seconds(store, delta_px),
        &[clip.offset_seconds() + start_second],
        &cut_snap_edges(clip, &drag.cut_id, displayed, &activity),
        store.editor.timeline_viewport,
        store.player.viewport.metrics.width_px,
        super::lanes::SNAP_THRESHOLD_PX,
    );
    let proposed = clip.fps().seconds_to_frames(start_second + snap.delta);
    let legal = clamp_cut_frame(clip, &drag.cut_id, proposed);
    drag.frame = legal.unwrap_or(drag.start_frame);
    // The guideline shows only while the cut sits where it snapped, not where a neighbour stops it.
    drag.guideline_second = if legal == Some(proposed) { snap.guideline_second } else { None };
    store.player.cut_drag = Some(drag);
}

/// The release: an edge cut trims, a cut dropped on a neighbour or an edge removes the part it
/// closes up, any other cut moves. Returns whether the press was a click (no drag), which opens a
/// real cut's popover.
pub fn cut_up(store: &mut Store) -> bool {
    use crate::store::videos::{move_cut, request_cut_removal, trim_video};
    let Some(drag) = store.player.cut_drag.take() else { return false };
    if !drag.moving {
        return true;
    }
    if drag.frame == drag.start_frame {
        return false;
    }
    let Some(clip) = committed_clip(store, &drag.video_id).cloned() else { return false };
    if let Some(side) = edge_cut_side(&drag.cut_id) {
        let _ = trim_video(store, &drag.video_id, side, drag.frame);
    } else if let Some(kept) = segment_kept_by_dropped_cut(&clip, &drag.cut_id, drag.frame) {
        let _ = request_cut_removal(store, &drag.video_id, &drag.cut_id, Some(&kept));
    } else {
        let _ = move_cut(store, &drag.video_id, &drag.cut_id, drag.frame);
    }
    false
}

/// The segment of a video clip under a timeline x.
pub fn segment_at(store: &Store, video_id: &str, x: f64) -> Option<String> {
    let second = store.editor.timeline_viewport.view_start + view_px_to_seconds(store, x);
    let displayed = &store.player.timeline.timeline().displayed;
    let clip = displayed.clips.iter().find(|clip| clip.id() == video_id)?;
    let frame = clip.fps().seconds_to_frames(second - clip.offset_seconds()).clamp(0, clip.frame_count() - 1);
    crate::video::segments::list_video_segments(clip).into_iter().find(|segment| frame >= segment.start_frame && frame < segment.end_frame).map(|segment| segment.key)
}

/// A primary press on a clip: with videos it selects the clip (and a video clip's segment under
/// the pointer). Without videos a clip cannot move, and the press pans as the lane background's.
pub fn clip_down(store: &mut Store, lane: ClipLane, x: f64) {
    use crate::store::videos::{select_clip, SelectedClip};
    if !store.video_import.has_videos() {
        surface_down(store, SurfaceGesture::Pan, x);
        return;
    }
    commit_nudge(store);
    let segment_key = lane.video_id().and_then(|video_id| segment_at(store, video_id, x));
    // The lane comes from the displayed clips, which are the store's.
    let _ = select_clip(store, Some(SelectedClip { lane: lane.clone(), segment_key }));
    clip_drag_down(store, &lane, x);
}

/// A press on an activity trim handle.
pub fn trim_down(store: &mut Store, edge: TrimEdge, x: f64) {
    let base = store.media.activity_trim;
    let window = ActivityWindow::new(activity_duration(store), base);
    let start_second = if edge == TrimEdge::Start { window.start_second } else { window.end_second };
    store.player.trim_drag = Some(TrimDrag { edge, start_x: x, start_second, base, draft: None, guideline_second: None });
}

/// The pointer moved over a pressed trim handle.
pub fn trim_move(store: &mut Store, x: f64) {
    let Some(mut drag) = store.player.trim_drag else { return };
    let delta_px = x - drag.start_x;
    if drag.draft.is_none() && delta_px.abs() < DRAG_THRESHOLD_PX {
        return;
    }
    let duration = activity_duration(store);
    let fixed: Vec<f64> = store.player.timeline.timeline().displayed.clips.iter().flat_map(clip_snap_edges).chain([0.0, duration]).collect();
    let snap = super::lanes::snap_clip_delta(
        view_px_to_seconds(store, delta_px),
        &[drag.start_second],
        &fixed,
        store.editor.timeline_viewport,
        store.player.viewport.metrics.width_px,
        super::lanes::SNAP_THRESHOLD_PX,
    );
    let second = drag.start_second + snap.delta;
    let trim = trim_activity_edge(drag.base, duration, drag.edge, second);
    let window = ActivityWindow::new(duration, trim);
    let edge_second = if drag.edge == TrimEdge::Start { window.start_second } else { window.end_second };
    drag.draft = Some(trim);
    // The guideline shows only while the edge sits where it snapped, not where the trim stops it.
    drag.guideline_second = if edge_second == second { snap.guideline_second } else { None };
    store.player.trim_drag = Some(drag);
}

/// The release commits the dragged trim, one undo step.
pub fn trim_up(store: &mut Store) {
    if let Some(TrimDrag { draft: Some(trim), .. }) = store.player.trim_drag.take() {
        store.media.set_activity_trim(trim);
    }
}

/// The displayed activity trim: the draft while a handle is dragged.
pub fn displayed_activity_trim(store: &Store) -> Option<ActivityTrim> {
    match store.player.trim_drag {
        Some(TrimDrag { draft: Some(trim), .. }) => trim,
        _ => store.media.activity_trim,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::player::reconcile_player;
    use crate::store::editor::{PreviewPlaybackState, TimelineViewport};
    use crate::store::media::ActivitySummary;
    use ovrley_core::activity::schema::ParsedActivity;

    fn store() -> Store {
        let mut store = Store::default();
        store.media.activity_summary = Some(ActivitySummary { duration_seconds: 100.0, ..ActivitySummary::of(&ParsedActivity::default()) });
        store.player.viewport.metrics.width_px = 400.0;
        reconcile_player(&mut store);
        store
    }

    #[test]
    fn the_axis_scrubs_and_commits_seconds() {
        let mut store = store();
        surface_down(&mut store, SurfaceGesture::Scrub, 100.0);
        assert_eq!((store.editor.preview_playback_state, store.editor.selected_second), (PreviewPlaybackState::Scrubbing, 25.0));
        assert!(store.player.is_dragging());
        surface_move(&mut store, 200.0);
        assert_eq!(store.editor.selected_second, 50.0);
        surface_up(&mut store, 1000.0);
        assert_eq!((store.editor.preview_playback_state, store.editor.selected_second), (PreviewPlaybackState::Paused, 100.0));
        assert!(!store.player.is_dragging());
    }

    #[test]
    fn the_lane_background_pans_by_the_pixel_delta() {
        let mut store = store();
        store.editor.set_timeline_viewport(TimelineViewport { view_start: 0.0, view_end: 40.0 }).unwrap();
        surface_down(&mut store, SurfaceGesture::Pan, 200.0);
        surface_move(&mut store, 100.0);
        assert_eq!(store.editor.timeline_viewport, TimelineViewport { view_start: 10.0, view_end: 50.0 });
        surface_up(&mut store, 100.0);
        assert_eq!(store.editor.preview_playback_state, PreviewPlaybackState::Paused);
    }

    #[test]
    fn a_trim_handle_drags_after_three_pixels_and_commits_once() {
        let mut store = store();
        trim_down(&mut store, TrimEdge::Start, 0.0);
        trim_move(&mut store, 2.0);
        assert_eq!(displayed_activity_trim(&store), None, "below the threshold it is a click");
        trim_move(&mut store, 40.0);
        assert_eq!(displayed_activity_trim(&store), Some(ActivityTrim { start_second: 10.0, end_second: 100.0 }));
        assert_eq!(store.media.activity_trim, None, "the draft is not committed while dragging");
        trim_up(&mut store);
        assert_eq!(store.media.activity_trim, Some(ActivityTrim { start_second: 10.0, end_second: 100.0 }));
        trim_down(&mut store, TrimEdge::End, 400.0);
        trim_up(&mut store);
        assert_eq!(store.media.activity_trim, Some(ActivityTrim { start_second: 10.0, end_second: 100.0 }), "a click commits nothing");
    }

    use crate::video::fixtures::*;
    use crate::store::videos::tests::store_with;

    fn clips_store(videos: Vec<crate::video::ImportedVideo>, offsets: &[(&str, f64)]) -> Store {
        let mut store = store_with(videos, offsets);
        store.media.activity_summary = Some(ActivitySummary { duration_seconds: 100.0, ..ActivitySummary::of(&ParsedActivity::default()) });
        store.player.viewport.metrics.width_px = 250.0;
        reconcile_player(&mut store);
        store.editor.set_timeline_viewport(TimelineViewport { view_start: 0.0, view_end: 100.0 }).unwrap();
        store
    }

    fn offset(store: &Store, id: &str) -> f64 {
        store.video_import.video_edits[id].offset_seconds
    }

    #[test]
    fn a_clip_drags_live_and_commits_a_frame_snapped_offset() {
        let mut store = clips_store(vec![simple("video-1", 20.0, 0)], &[("video-1", 5.0)]);
        clip_down(&mut store, ClipLane::Video("video-1".into()), 100.0);
        assert!(store.player.is_dragging());
        assert_eq!(store.video_import.video_drag_preview.as_ref().map(|preview| preview.delta_seconds), Some(0.0));
        clip_move(&mut store, 103.0);
        assert!((store.video_import.video_drag_preview.as_ref().unwrap().delta_seconds - 1.2).abs() < 1e-9);
        clip_up(&mut store, 103.0);
        assert!((offset(&store, "video-1") - 6.2).abs() < 1e-9);
        assert_eq!(store.video_import.video_drag_preview, None);
        assert!(!store.player.is_dragging());
    }

    #[test]
    fn a_clip_snaps_to_the_activity_and_to_other_clips_exactly() {
        let mut store = clips_store(vec![simple("video-1", 20.0, 0)], &[("video-1", 5.0)]);
        clip_down(&mut store, ClipLane::Video("video-1".into()), 100.0);
        clip_move(&mut store, 88.0);
        assert_eq!(store.player.clip_drag.as_ref().unwrap().guideline_second, Some(0.0));
        clip_up(&mut store, 88.0);
        assert_eq!(offset(&store, "video-1"), 0.0);

        let mut store = clips_store(vec![simple("first", 20.0, 0), simple("second", 10.0, 1)], &[("first", 5.03), ("second", 40.0)]);
        clip_down(&mut store, ClipLane::Video("second".into()), 100.0);
        clip_move(&mut store, 63.0);
        assert!((store.player.clip_drag.as_ref().unwrap().guideline_second.unwrap() - 25.03).abs() < 1e-9);
        clip_up(&mut store, 63.0);
        assert_eq!(offset(&store, "second"), 5.03 + 20.0, "the snapped edge commits exactly");
    }

    #[test]
    fn trimmed_edges_cuts_and_the_activity_trim_snap_both_ways() {
        let mut store = clips_store(vec![simple("first", 20.0, 0), simple("second", 10.0, 1)], &[("first", 5.0), ("second", 40.0)]);
        std::rc::Rc::make_mut(&mut store.video_import.video_edits).insert("first".into(), ovrley_core::media::edits::VideoEdits { offset_seconds: 5.0, ..cut_edits(&[cut("tail", 300, excluded())], SegmentEdits::INCLUDED) });
        std::rc::Rc::make_mut(&mut store.video_import.video_edits).insert("second".into(), ovrley_core::media::edits::VideoEdits { offset_seconds: 40.0, ..cut_edits(&[cut("head", 150, SegmentEdits::INCLUDED)], excluded()) });
        store.media.set_activity_trim(Some(ActivityTrim { start_second: 30.0, end_second: 100.0 }));
        reconcile_player(&mut store);
        assert_eq!(lane_movement(&store, &ClipLane::Activity).fixed_edges, [0.0, 100.0, 30.0, 100.0]);

        clip_down(&mut store, ClipLane::Video("second".into()), 150.0);
        clip_move(&mut store, 75.0);
        assert_eq!(store.player.clip_drag.as_ref().unwrap().guideline_second, Some(15.0), "the trimmed start onto the other trim");
        clip_up(&mut store, 75.0);
        assert_eq!(offset(&store, "second"), 10.0);
        reconcile_player(&mut store);

        trim_down(&mut store, TrimEdge::Start, 75.0);
        trim_move(&mut store, 13.0);
        assert_eq!(displayed_activity_trim(&store), Some(ActivityTrim { start_second: 5.0, end_second: 100.0 }), "the activity trim onto a clip's start");
        assert_eq!(store.player.trim_drag.unwrap().guideline_second, Some(5.0));
        trim_move(&mut store, 36.0);
        assert_eq!(displayed_activity_trim(&store), Some(ActivityTrim { start_second: 15.0, end_second: 100.0 }), "and onto a trimmed edge");
        trim_move(&mut store, 80.0);
        assert_eq!(store.player.trim_drag.unwrap().guideline_second, None);
    }

    #[test]
    fn nudges_accumulate_per_lane_and_commit_once() {
        let mut store = clips_store(vec![simple("first", 20.0, 0), simple("second", 10.0, 1)], &[("first", 5.03), ("second", 40.0)]);
        nudge_lane(&mut store, ClipLane::Video("first".into()), -0.1);
        nudge_lane(&mut store, ClipLane::Video("first".into()), -0.1);
        assert!((store.video_import.video_drag_preview.as_ref().unwrap().delta_seconds + 0.2).abs() < 1e-9);
        commit_nudge(&mut store);
        assert!((offset(&store, "first") - 145.0 / 30.0).abs() < 1e-9);
        assert_eq!(store.video_import.video_drag_preview, None);
        reconcile_player(&mut store);
        nudge_lane(&mut store, ClipLane::Activity, 0.1);
        assert_eq!(store.video_import.video_drag_preview.as_ref().map(|preview| (preview.video_id.clone(), preview.delta_seconds)), Some((None, -0.1)));
        commit_nudge(&mut store);
        assert!((offset(&store, "first") - 142.0 / 30.0).abs() < 1e-9, "the shared shift snaps the earliest clip");
    }

    #[test]
    fn the_edge_zone_scrolls_the_view_during_a_drag() {
        let mut store = clips_store(vec![simple("video-1", 20.0, 0)], &[("video-1", 50.0)]);
        store.editor.set_timeline_viewport(TimelineViewport { view_start: 40.0, view_end: 60.0 }).unwrap();
        clip_down(&mut store, ClipLane::Video("video-1".into()), 125.0);
        clip_move(&mut store, 249.0);
        assert!(clip_drag_in_edge_zone(&store));
        let before = store.editor.timeline_viewport.view_start;
        assert!(clip_drag_auto_scroll(&mut store, std::time::Instant::now()));
        assert!(store.editor.timeline_viewport.view_start > before);
    }

    fn cut_clip(cuts: &[(String, i64, SegmentEdits)], offset: f64) -> Clip {
        let mut edits = cut_edits(cuts, SegmentEdits::INCLUDED);
        edits.offset_seconds = offset;
        clip(simple("ride", 10.0, 0), edits)
    }

    #[test]
    fn a_pressed_cut_belongs_to_its_part_and_a_dragged_start_edge_carries_the_selection() {
        let ride = cut_clip(&[cut("cut", 150, excluded())], 0.0);
        assert_eq!(segment_of_cut(&ride, EDGE_START).unwrap(), "start");
        assert_eq!(segment_of_cut(&ride, EDGE_END).unwrap(), "cut");
        assert_eq!(segment_of_cut(&ride, "cut").unwrap(), "start");
        let selection = SelectedClip { lane: ClipLane::Video("ride".into()), segment_key: Some("start".into()) };
        let draft = |cut_id: &str, frame| CutDraft { video_id: "ride".into(), cut_id: cut_id.into(), frame };
        assert_eq!(apply_cut_draft_to_selection(Some(&selection), Some(&draft(EDGE_START, 40))).unwrap().segment_key.as_deref(), Some(EDGE_START));
        assert_eq!(apply_cut_draft_to_selection(Some(&selection), Some(&draft(EDGE_END, 280))), Some(selection.clone()));
        assert_eq!(apply_cut_draft_to_selection(Some(&selection), None), Some(selection));
    }

    #[test]
    fn outer_cuts_reach_their_neighbours_and_dropped_there_keep_the_other_side() {
        let twice = cut_clip(&[cut("first", 100, SegmentEdits::INCLUDED), cut("last", 200, SegmentEdits::INCLUDED)], 100.0);
        assert_eq!(clamp_cut_frame(&twice, "first", -20), Some(0));
        assert_eq!(clamp_cut_frame(&twice, "first", 250), Some(200));
        assert_eq!(clamp_cut_frame(&twice, "last", 50), Some(100));
        assert_eq!(clamp_cut_frame(&twice, "last", 400), Some(300));
        assert_eq!(segment_kept_by_dropped_cut(&twice, "first", 0).as_deref(), Some("first"));
        assert_eq!(segment_kept_by_dropped_cut(&twice, "first", 200).as_deref(), Some("start"));
        assert_eq!(segment_kept_by_dropped_cut(&twice, "last", 100).as_deref(), Some("last"));
        assert_eq!(segment_kept_by_dropped_cut(&twice, "last", 300).as_deref(), Some("first"));
        assert_eq!(segment_kept_by_dropped_cut(&twice, "first", 150), None);
        let other = clip(simple("other", 5.0, 1), ovrley_core::media::edits::VideoEdits { offset_seconds: 120.0, ..Default::default() });
        let clips = [twice.clone(), other];
        assert_eq!(cut_snap_edges(&twice, "first", &clips, &[0.0, 300.0]), [100.0, 110.0, 100.0 + 200.0 / 30.0, 120.0, 125.0, 0.0, 300.0]);
        assert_eq!(cut_snap_edges(&twice, EDGE_START, &clips, &[]), [100.0, 110.0, 120.0, 125.0]);
        let mut edits = cut_edits(&[cut("trim", 30, SegmentEdits::INCLUDED), cut("gap", 60, excluded()), cut("back", 90, SegmentEdits::INCLUDED)], excluded());
        edits.offset_seconds = 120.0;
        let trimmed = clip(simple("trimmed", 10.0, 1), edits);
        let clips = [twice.clone(), trimmed];
        assert_eq!(
            cut_snap_edges(&twice, EDGE_START, &clips, &[0.0, 300.0, 5.0, 250.0]),
            [100.0, 110.0, 120.0, 130.0, 121.0, 122.0, 123.0, 0.0, 300.0, 5.0, 250.0],
            "other clips' trims and gaps, and the activity trim"
        );
    }

    #[test]
    fn edge_cuts_stop_before_the_nearest_cut_and_show_as_a_trim_while_dragged() {
        let ride = cut_clip(&[cut("cut", 150, excluded())], 0.0);
        assert_eq!(super::super::lanes::edge_cuts(&ride), [Cut { id: EDGE_START.into(), frame: 0 }]);
        assert_eq!(clamp_cut_frame(&ride, EDGE_START, 40), Some(40));
        assert_eq!(clamp_cut_frame(&ride, EDGE_START, 200), Some(149));
        assert_eq!(clamp_cut_frame(&ride, EDGE_START, -5), None);
        let uncut = cut_clip(&[], 0.0);
        assert_eq!(clamp_cut_frame(&uncut, EDGE_END, 280), Some(280));
        assert_eq!(clamp_cut_frame(&uncut, EDGE_END, 300), None);
        let shown = apply_cut_draft(std::slice::from_ref(&ride), Some(&CutDraft { video_id: "ride".into(), cut_id: EDGE_START.into(), frame: 40 })).remove(0);
        assert_eq!(shown.cuts(), [Cut { id: EDGE_START.into(), frame: 40 }, Cut { id: "cut".into(), frame: 150 }]);
        assert_eq!(shown.segment("start"), &SegmentEdits { excluded: true, transition_in: None, skip_overlay: false });
        assert_eq!(shown.segment(EDGE_START), ride.segment("start"));
        assert_eq!(clamp_cut_frame(&shown, EDGE_START, 100), Some(100), "its own draft does not limit it");
    }

    #[test]
    fn a_cut_drag_commits_once_and_a_still_press_is_a_click() {
        let mut store = clips_store(vec![simple("ride", 100.0, 0)], &[]);
        let cut_id = crate::store::videos::cut_video(&mut store, "ride", 1500).unwrap();
        reconcile_player(&mut store);
        // 250 px over 100 s: 2.5 px per second. The cut sits at 50 s, 125 px.
        cut_down(&mut store, "ride", &cut_id, 125.0);
        cut_move(&mut store, 126.0);
        assert!(cut_up(&mut store), "under 3 px it is a click");
        cut_down(&mut store, "ride", &cut_id, 125.0);
        cut_move(&mut store, 150.0);
        assert_eq!(store.player.cut_drag.as_ref().unwrap().draft().unwrap().frame, 1800);
        assert!(!cut_up(&mut store));
        assert_eq!(store.video_import.video_edits["ride"].cuts[0].frame, 1800);
        reconcile_player(&mut store);
        cut_down(&mut store, "ride", EDGE_START, 0.0);
        cut_move(&mut store, 25.0);
        cut_up(&mut store);
        assert!(store.video_import.video_edits["ride"].segments["start"].excluded, "a dragged edge cut trims");
    }
}
