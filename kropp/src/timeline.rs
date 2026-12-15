use crate::theme::{ACCENT, BORDER, TEXT_MUTED};
use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontId, Pos2, Rect, Rounding, Sense, Stroke, TextureHandle,
    Ui, Vec2,
};

pub const MIN_TRIM_GAP_SECS: f64 = 0.2;
const TIMELINE_TOTAL_HEIGHT: f32 = 68.0;
const FILMSTRIP_HEIGHT: f32 = 50.0;
const HANDLE_WIDTH: f32 = 10.0;
const HANDLE_HIT_HALF: f32 = 8.0;

const TRACK_BG: Color32 = Color32::from_rgb(0x08, 0x09, 0x0B);
const TILE_PLACEHOLDER: Color32 = Color32::from_rgb(0x11, 0x13, 0x18);
const DIM_OVERLAY: Color32 = Color32::from_rgba_premultiplied(6, 7, 8, 185);
const PLAYHEAD_COLOR: Color32 = Color32::from_rgb(0xF0, 0xF6, 0xFC);
const HANDLE_HOVER_COLOR: Color32 = Color32::from_rgb(0x79, 0xBA, 0xFF);
const HANDLE_NOTCH_COLOR: Color32 = Color32::from_rgb(0x0E, 0x0F, 0x12);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimelineDrag {
    #[default]
    None,
    StartHandle,
    EndHandle,
    Playhead,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TimelineOutput {
    pub seek_to: Option<f64>,
    pub trim_changed: bool,
    pub interacted: bool,
}

/// Converts a timestamp in seconds to an X coordinate within `[min_x .. min_x + width]`.
pub fn time_to_x(time: f64, total_dur: f64, min_x: f32, width: f32) -> f32 {
    if total_dur <= 0.0 || width <= 0.0 {
        return min_x;
    }
    let frac = (time / total_dur).clamp(0.0, 1.0) as f32;
    min_x + frac * width
}

/// Converts an X coordinate within `[min_x .. min_x + width]` to a timestamp in seconds.
pub fn x_to_time(x: f32, total_dur: f64, min_x: f32, width: f32) -> f64 {
    if total_dur <= 0.0 || width <= 0.0 {
        return 0.0;
    }
    let frac = ((x - min_x) / width).clamp(0.0, 1.0) as f64;
    frac * total_dur
}

/// Clamps a candidate `trim_start` so it stays within `[0.0 .. trim_end - min_gap]`.
pub fn clamp_trim_start(candidate: f64, trim_end: f64, total_dur: f64, min_gap: f64) -> f64 {
    let max_start = (trim_end.min(total_dur) - min_gap).max(0.0);
    candidate.clamp(0.0, max_start)
}

/// Clamps a candidate `trim_end` so it stays within `[trim_start + min_gap .. total_dur]`.
pub fn clamp_trim_end(candidate: f64, trim_start: f64, total_dur: f64, min_gap: f64) -> f64 {
    let total = total_dur.max(0.0);
    let min_end = (trim_start + min_gap).min(total);
    candidate.clamp(min_end, total)
}

/// Picks a clean tick spacing in seconds so labels stay readable across the timeline width.
pub fn compute_tick_interval(total_dur: f64) -> f64 {
    if total_dur <= 6.0 {
        1.0
    } else if total_dur <= 15.0 {
        2.0
    } else if total_dur <= 40.0 {
        5.0
    } else if total_dur <= 90.0 {
        10.0
    } else if total_dur <= 180.0 {
        30.0
    } else {
        60.0
    }
}

/// Renders the interactive filmstrip timeline with draggable Start/End trim handles and playhead.
#[allow(clippy::too_many_arguments)]
pub fn render_timeline(
    ui: &mut Ui,
    total_dur: f64,
    trim_start: &mut f64,
    trim_end: &mut f64,
    playhead: &mut f64,
    thumbs: &[Option<TextureHandle>],
    drag: &mut TimelineDrag,
    enabled: bool,
) -> TimelineOutput {
    let mut output = TimelineOutput::default();

    let avail_w = ui.available_width().max(200.0);
    let (full_rect, resp) = ui.allocate_exact_size(
        Vec2::new(avail_w, TIMELINE_TOTAL_HEIGHT),
        if enabled {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        },
    );

    let track_rect = Rect::from_min_size(full_rect.min, Vec2::new(avail_w, FILMSTRIP_HEIGHT));
    let ruler_top = track_rect.bottom() + 2.0;
    let inner_min_x = track_rect.left() + HANDLE_WIDTH * 0.5;
    let inner_w = (track_rect.width() - HANDLE_WIDTH).max(1.0);

    let start_x = time_to_x(*trim_start, total_dur, inner_min_x, inner_w);
    let end_x = time_to_x(*trim_end, total_dur, inner_min_x, inner_w);

    // Handle pointer interaction before painting so visual feedback is 0-frame latency.
    if enabled && total_dur > 0.05 {
        let pointer_pos = ui.input(|i| i.pointer.interact_pos());

        if resp.drag_started() || (resp.clicked() && *drag == TimelineDrag::None) {
            if let Some(pos) = pointer_pos {
                let d_start = (pos.x - start_x).abs();
                let d_end = (pos.x - end_x).abs();
                let in_track_y = pos.y >= track_rect.top() - 4.0 && pos.y <= track_rect.bottom() + 4.0;

                if in_track_y && d_start <= HANDLE_HIT_HALF && d_start <= d_end {
                    *drag = TimelineDrag::StartHandle;
                } else if in_track_y && d_end <= HANDLE_HIT_HALF {
                    *drag = TimelineDrag::EndHandle;
                } else {
                    *drag = TimelineDrag::Playhead;
                }
            }
        }

        if resp.dragged() || resp.clicked() {
            if let Some(pos) = pointer_pos {
                let t = x_to_time(pos.x, total_dur, inner_min_x, inner_w);
                match *drag {
                    TimelineDrag::StartHandle => {
                        let clamped = clamp_trim_start(t, *trim_end, total_dur, MIN_TRIM_GAP_SECS);
                        if (clamped - *trim_start).abs() > 1e-4 {
                            *trim_start = clamped;
                            output.trim_changed = true;
                        }
                        *playhead = *trim_start;
                        output.seek_to = Some(*trim_start);
                        output.interacted = true;
                    }
                    TimelineDrag::EndHandle => {
                        let clamped = clamp_trim_end(t, *trim_start, total_dur, MIN_TRIM_GAP_SECS);
                        if (clamped - *trim_end).abs() > 1e-4 {
                            *trim_end = clamped;
                            output.trim_changed = true;
                        }
                        *playhead = *trim_end;
                        output.seek_to = Some(*trim_end);
                        output.interacted = true;
                    }
                    TimelineDrag::Playhead => {
                        *playhead = t.clamp(0.0, total_dur);
                        output.seek_to = Some(*playhead);
                        output.interacted = true;
                    }
                    TimelineDrag::None => {}
                }
            }
        }

        if resp.drag_stopped() || (!resp.dragged() && !ui.input(|i| i.pointer.primary_down())) {
            *drag = TimelineDrag::None;
        }

        // Hover cursor feedback.
        if let Some(hover_pos) = resp.hover_pos() {
            let near_handle = (hover_pos.x - start_x).abs() <= HANDLE_HIT_HALF
                || (hover_pos.x - end_x).abs() <= HANDLE_HIT_HALF;
            if *drag == TimelineDrag::StartHandle
                || *drag == TimelineDrag::EndHandle
                || (near_handle && hover_pos.y <= track_rect.bottom())
            {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            } else {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
        }
    } else {
        *drag = TimelineDrag::None;
    }

    // Recompute coordinates after any drag updates.
    let start_x = time_to_x(*trim_start, total_dur, inner_min_x, inner_w);
    let end_x = time_to_x(*trim_end, total_dur, inner_min_x, inner_w);
    let playhead_x = time_to_x(*playhead, total_dur, inner_min_x, inner_w);

    let painter = ui.painter();

    // 1. Track background.
    painter.rect_filled(track_rect, Rounding::same(2.0), TRACK_BG);

    // 2. Filmstrip tiles.
    let tile_count = thumbs.len().max(1);
    let tile_w = track_rect.width() / tile_count as f32;
    let uv_full = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
    for (i, thumb) in thumbs.iter().enumerate() {
        let tile_rect = Rect::from_min_max(
            Pos2::new(track_rect.left() + i as f32 * tile_w, track_rect.top()),
            Pos2::new(
                (track_rect.left() + (i + 1) as f32 * tile_w).min(track_rect.right()),
                track_rect.bottom(),
            ),
        );
        if let Some(tex) = thumb {
            painter.image(tex.id(), tile_rect, uv_full, Color32::WHITE);
        } else {
            painter.rect_filled(tile_rect.shrink(0.5), Rounding::ZERO, TILE_PLACEHOLDER);
        }
    }

    // 3. Dim excluded regions outside [trim_start .. trim_end].
    if start_x > track_rect.left() {
        let left_dim = Rect::from_min_max(
            track_rect.min,
            Pos2::new(start_x.clamp(track_rect.left(), track_rect.right()), track_rect.bottom()),
        );
        painter.rect_filled(left_dim, Rounding::ZERO, DIM_OVERLAY);
    }
    if end_x < track_rect.right() {
        let right_dim = Rect::from_min_max(
            Pos2::new(end_x.clamp(track_rect.left(), track_rect.right()), track_rect.top()),
            track_rect.max,
        );
        painter.rect_filled(right_dim, Rounding::ZERO, DIM_OVERLAY);
    }

    // 4. Subtle outer border around track.
    painter.rect_stroke(track_rect, Rounding::same(2.0), Stroke::new(1.0_f32, BORDER));

    // 5. Crisp #58A6FF selection border & draggable Start / End trim handles.
    if total_dur > 0.05 {
        let sel_rect = Rect::from_min_max(
            Pos2::new(start_x, track_rect.top()),
            Pos2::new(end_x.max(start_x + 1.0), track_rect.bottom()),
        );
        painter.rect_stroke(sel_rect, Rounding::ZERO, Stroke::new(2.0_f32, ACCENT));

        let hover_x = resp.hover_pos().map(|p| p.x);
        let start_active = *drag == TimelineDrag::StartHandle
            || hover_x.is_some_and(|hx| (hx - start_x).abs() <= HANDLE_HIT_HALF);
        let end_active = *drag == TimelineDrag::EndHandle
            || hover_x.is_some_and(|hx| (hx - end_x).abs() <= HANDLE_HIT_HALF);

        draw_trim_handle(painter, start_x, track_rect, start_active);
        draw_trim_handle(painter, end_x, track_rect, end_active);

        // 6. Crisp white Playhead line + top triangle marker.
        painter.line_segment(
            [
                Pos2::new(playhead_x, track_rect.top()),
                Pos2::new(playhead_x, track_rect.bottom()),
            ],
            Stroke::new(1.5_f32, PLAYHEAD_COLOR),
        );
        let tri = vec![
            Pos2::new(playhead_x - 5.0, track_rect.top()),
            Pos2::new(playhead_x + 5.0, track_rect.top()),
            Pos2::new(playhead_x, track_rect.top() + 6.0),
        ];
        painter.add(egui::Shape::convex_polygon(tri, PLAYHEAD_COLOR, Stroke::NONE));
    }

    // 7. Bottom time tick labels.
    if total_dur > 0.05 {
        let step = compute_tick_interval(total_dur);
        let mut t = 0.0;
        let font = FontId::monospace(9.5);
        while t <= total_dur + 0.001 {
            let tx = time_to_x(t.min(total_dur), total_dur, inner_min_x, inner_w);
            painter.line_segment(
                [Pos2::new(tx, track_rect.bottom()), Pos2::new(tx, ruler_top + 2.0)],
                Stroke::new(1.0_f32, BORDER),
            );
            let label = format!("{:.0}s", t.min(total_dur));
            let align = if t == 0.0 {
                Align2::LEFT_TOP
            } else if (total_dur - t).abs() < step * 0.45 {
                Align2::RIGHT_TOP
            } else {
                Align2::CENTER_TOP
            };
            painter.text(Pos2::new(tx, ruler_top + 2.0), align, label, font.clone(), TEXT_MUTED);
            t += step;
        }
    }

    output
}

fn draw_trim_handle(painter: &egui::Painter, center_x: f32, track_rect: Rect, active: bool) {
    let half_w = HANDLE_WIDTH * 0.5;
    let rect = Rect::from_min_max(
        Pos2::new(center_x - half_w, track_rect.top()),
        Pos2::new(center_x + half_w, track_rect.bottom()),
    );
    let fill = if active { HANDLE_HOVER_COLOR } else { ACCENT };
    painter.rect_filled(rect, Rounding::same(2.0), fill);

    // Subtle center grip notch (two vertical hairline dashes).
    let cy = rect.center().y;
    let notch_h = 10.0;
    for dx in [-1.5_f32, 1.5_f32] {
        painter.line_segment(
            [
                Pos2::new(center_x + dx, cy - notch_h * 0.5),
                Pos2::new(center_x + dx, cy + notch_h * 0.5),
            ],
            Stroke::new(1.0_f32, HANDLE_NOTCH_COLOR),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_and_x_roundtrip_accurately() {
        let min_x = 20.0_f32;
        let width = 600.0_f32;
        let total = 30.0_f64;

        for &t in &[0.0, 3.75, 15.0, 29.5, 30.0] {
            let x = time_to_x(t, total, min_x, width);
            let back = x_to_time(x, total, min_x, width);
            assert!((back - t).abs() < 1e-4, "t={t} -> x={x} -> back={back}");
        }

        // Clamping out-of-bounds coordinates
        assert_eq!(x_to_time(min_x - 50.0, total, min_x, width), 0.0);
        assert_eq!(x_to_time(min_x + width + 50.0, total, min_x, width), total);
        assert_eq!(time_to_x(-5.0, total, min_x, width), min_x);
        assert_eq!(time_to_x(99.0, total, min_x, width), min_x + width);
        assert_eq!(x_to_time(100.0, 0.0, min_x, width), 0.0);
    }

    #[test]
    fn trim_range_clamping_enforces_min_gap_and_bounds() {
        // Start cannot cross end - 0.2
        assert!((clamp_trim_start(10.0, 8.0, 30.0, 0.2) - 7.8).abs() < 1e-6);
        assert_eq!(clamp_trim_start(-2.0, 8.0, 30.0, 0.2), 0.0);
        assert!((clamp_trim_start(3.5, 8.0, 30.0, 0.2) - 3.5).abs() < 1e-6);

        // End cannot cross start + 0.2 or exceed total
        assert!((clamp_trim_end(2.0, 5.0, 30.0, 0.2) - 5.2).abs() < 1e-6);
        assert_eq!(clamp_trim_end(40.0, 5.0, 30.0, 0.2), 30.0);
        assert!((clamp_trim_end(18.5, 5.0, 30.0, 0.2) - 18.5).abs() < 1e-6);
    }

    #[test]
    fn tick_interval_scales_with_duration() {
        assert_eq!(compute_tick_interval(4.0), 1.0);
        assert_eq!(compute_tick_interval(12.0), 2.0);
        assert_eq!(compute_tick_interval(30.0), 5.0);
        assert_eq!(compute_tick_interval(60.0), 10.0);
        assert_eq!(compute_tick_interval(120.0), 30.0);
        assert_eq!(compute_tick_interval(300.0), 60.0);
    }
}
