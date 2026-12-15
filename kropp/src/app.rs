use crate::clips::{self, ClipEntry, ClipMetadata, ExportResult, DISCORD_LIMIT_BYTES};
use crate::form::{
    ConfigForm, AUDIO_BITRATE_PRESETS_KBPS, AUDIO_SAMPLE_RATES, DURATION_PRESETS, FPS_PRESETS,
    RESOLUTION_PRESETS,
};
use crate::player::{ClipPlayer, PlayerEvent, FILMSTRIP_COUNT, PREVIEW_MAX_H, PREVIEW_MAX_W};
use crate::theme::{
    self, field_row, flat_button, muted_unit, preset_pill, section_card, text_input, ACCENT,
    ACCENT_FILL, BG, BORDER, ERROR, RADIUS, STATUS_RUNNING, STATUS_STOPPED, SURFACE, SURFACE_HOVER,
    TEXT_MUTED, TEXT_PRIMARY,
};
use crate::timeline::{self, TimelineDrag, MIN_TRIM_GAP_SECS};
use crate::win_dialog;
use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, FontId, Layout, Margin, Pos2, Rect, RichText,
    Rounding, Sense, Stroke, TextureOptions, Vec2,
};
use kripp_shared::audio_devices::{self, AudioInputDevice};
use kripp_shared::config::Config;
use kripp_shared::ipc;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const SETTINGS_WINDOW_SIZE: [f32; 2] = [540.0, 620.0];
const CLIPS_WINDOW_SIZE: [f32; 2] = [980.0, 700.0];
const LEFT_PANE_WIDTH: f32 = 240.0;
const VIDEO_CANVAS_BG: Color32 = Color32::from_rgb(0x08, 0x09, 0x0B);
const OVERLAY_PILL_BG: Color32 = Color32::from_rgba_premultiplied(8, 9, 11, 200);

const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const FAST_RECHECK_DELAY: Duration = Duration::from_millis(350);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Settings,
    Clips,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipFolderView {
    Clips,
    Edit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportKind {
    Trim,
    Discord,
}

#[derive(Debug, Clone)]
enum Feedback {
    Info(String),
    Success(String),
    Error(String),
}

enum WorkerMsg {
    ScanFinished {
        seq: u64,
        result: Result<Vec<ClipEntry>, String>,
    },
    ProbeReady {
        path: PathBuf,
        result: Result<ClipMetadata, String>,
    },
    ExportProgress {
        label: String,
        progress: f32,
    },
    ExportFinished {
        kind: ExportKind,
        result: Result<ExportResult, String>,
    },
}

struct ClipsState {
    loaded: bool,
    scanning: bool,
    scan_seq: u64,
    folder_view: ClipFolderView,
    pending_select_path: Option<PathBuf>,
    entries: Vec<ClipEntry>,
    selected_path: Option<PathBuf>,
    selected_meta: Option<ClipMetadata>,
    trim_start: f64,
    trim_end: f64,
    playhead: f64,
    playing: bool,
    preview_tex: Option<egui::TextureHandle>,
    preview_loading: bool,
    preview_error: Option<String>,
    filmstrip_thumbs: Vec<Option<egui::TextureHandle>>,
    timeline_drag: TimelineDrag,
    export_name: String,
    exporting: Option<(String, f32)>,
    last_export: Option<(ExportKind, ExportResult)>,
    feedback: Option<Feedback>,
}

impl Default for ClipsState {
    fn default() -> Self {
        Self {
            loaded: false,
            scanning: false,
            scan_seq: 0,
            folder_view: ClipFolderView::Clips,
            pending_select_path: None,
            entries: Vec::new(),
            selected_path: None,
            selected_meta: None,
            trim_start: 0.0,
            trim_end: 0.0,
            playhead: 0.0,
            playing: false,
            preview_tex: None,
            preview_loading: false,
            preview_error: None,
            filmstrip_thumbs: vec![None; FILMSTRIP_COUNT],
            timeline_drag: TimelineDrag::None,
            export_name: String::new(),
            exporting: None,
            last_export: None,
            feedback: None,
        }
    }
}

pub struct KroppApp {
    active_tab: ActiveTab,
    config_path: PathBuf,
    form: ConfigForm,
    mic_devices: Vec<AudioInputDevice>,
    kripp_running: bool,
    last_status_check: Instant,
    next_check_interval: Duration,
    feedback: Option<Feedback>,
    clips: ClipsState,
    player: ClipPlayer,
    worker_tx: Sender<WorkerMsg>,
    worker_rx: Receiver<WorkerMsg>,
}

impl KroppApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply_theme(&cc.egui_ctx);

        let config_path = ipc::default_config_path();
        let (cfg, initial_feedback) = match Config::load_or_create_default(&config_path) {
            Ok(c) => (c, None),
            Err(err) => (
                Config::default(),
                Some(Feedback::Error(format!("Config parse error: {err}"))),
            ),
        };

        let mic_devices = audio_devices::list_mic_devices().unwrap_or_default();
        let (worker_tx, worker_rx) = mpsc::channel();
        let repaint_ctx = cc.egui_ctx.clone();
        let player = ClipPlayer::spawn(Arc::new(move || repaint_ctx.request_repaint()));

        Self {
            active_tab: ActiveTab::Settings,
            config_path,
            form: ConfigForm::from_config(&cfg),
            mic_devices,
            kripp_running: ipc::is_kripp_running(),
            last_status_check: Instant::now(),
            next_check_interval: STATUS_POLL_INTERVAL,
            feedback: initial_feedback,
            clips: ClipsState::default(),
            player,
            worker_tx,
            worker_rx,
        }
    }

    fn refresh_mic_devices(&mut self) {
        match audio_devices::list_mic_devices() {
            Ok(list) => {
                let count = list.len();
                self.mic_devices = list;
                self.feedback = Some(Feedback::Info(format!(
                    "Found {count} active mic device{}",
                    if count == 1 { "" } else { "s" }
                )));
            }
            Err(err) => {
                self.feedback = Some(Feedback::Error(format!("Mic scan failed: {err}")));
            }
        }
    }

    fn output_dir_path(&self) -> PathBuf {
        PathBuf::from(self.form.output_dir.trim())
    }

    fn active_clips_dir(&self) -> PathBuf {
        match self.clips.folder_view {
            ClipFolderView::Clips => self.output_dir_path(),
            ClipFolderView::Edit => self.output_dir_path().join("Edit"),
        }
    }

    fn clear_clip_selection(&mut self) {
        self.clips.selected_path = None;
        self.clips.selected_meta = None;
        self.clips.export_name.clear();
        self.clips.preview_tex = None;
        self.clips.preview_loading = false;
        self.clips.preview_error = None;
        self.clips.filmstrip_thumbs = vec![None; FILMSTRIP_COUNT];
        self.clips.timeline_drag = TimelineDrag::None;
        self.clips.playing = false;
        self.player.close();
    }

    fn switch_folder_view(
        &mut self,
        view: ClipFolderView,
        select_after: Option<PathBuf>,
        ctx: &egui::Context,
    ) {
        if self.clips.folder_view == view && select_after.is_none() {
            return;
        }
        self.clips.folder_view = view;
        self.clips.pending_select_path = select_after;
        self.clips.entries.clear();
        self.clips.last_export = None;
        self.clips.feedback = None;
        self.clear_clip_selection();
        self.start_clip_scan(ctx);
    }

    fn switch_tab(&mut self, ctx: &egui::Context, tab: ActiveTab) {
        if self.active_tab == tab {
            return;
        }
        self.active_tab = tab;
        match tab {
            ActiveTab::Clips => {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::from(
                    CLIPS_WINDOW_SIZE,
                )));
                if !self.clips.loaded {
                    self.start_clip_scan(ctx);
                } else if let Some(path) = self.clips.selected_path.clone() {
                    self.clips.playing = false;
                    self.clips.preview_loading = self.clips.preview_tex.is_none();
                    self.clips.preview_error = None;
                    self.player.open(path, PREVIEW_MAX_W, PREVIEW_MAX_H);
                }
            }
            ActiveTab::Settings => {
                self.clips.playing = false;
                self.player.close();
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::from(
                    SETTINGS_WINDOW_SIZE,
                )));
            }
        }
    }

    fn start_clip_scan(&mut self, ctx: &egui::Context) {
        self.clips.loaded = true;
        self.clips.scanning = true;
        self.clips.scan_seq = self.clips.scan_seq.wrapping_add(1);
        let seq = self.clips.scan_seq;
        let dir = self.active_clips_dir();
        let tx = self.worker_tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let result = clips::scan_clips(&dir);
            let _ = tx.send(WorkerMsg::ScanFinished { seq, result });
            repaint.request_repaint();
        });
    }

    fn select_clip(&mut self, path: PathBuf, known_duration: Option<f64>, ctx: &egui::Context) {
        let initial_dur = known_duration.unwrap_or(0.0).max(0.0);
        self.clips.export_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        self.clips.selected_path = Some(path.clone());
        self.clips.selected_meta = None;
        self.clips.trim_start = 0.0;
        self.clips.trim_end = initial_dur;
        self.clips.playhead = 0.0;
        self.clips.playing = false;
        self.clips.preview_tex = None;
        self.clips.preview_loading = true;
        self.clips.preview_error = None;
        self.clips.filmstrip_thumbs = vec![None; FILMSTRIP_COUNT];
        self.clips.timeline_drag = TimelineDrag::None;
        self.clips.last_export = None;
        self.clips.feedback = None;

        // Open immediately in persistent background player (decodes frame 0 + filmstrip).
        self.player.open(path.clone(), PREVIEW_MAX_W, PREVIEW_MAX_H);

        // Probe full metadata on background thread.
        let tx = self.worker_tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let res = clips::probe_clip(&path);
            let _ = tx.send(WorkerMsg::ProbeReady { path, result: res });
            repaint.request_repaint();
        });
    }

    fn active_clip_duration(&self) -> f64 {
        if let Some(meta) = &self.clips.selected_meta {
            return meta.duration_secs.max(0.0);
        }
        if let Some(sel) = &self.clips.selected_path {
            if let Some(entry) = self.clips.entries.iter().find(|e| &e.path == sel) {
                if let Some(d) = entry.duration_secs {
                    return d.max(0.0);
                }
            }
        }
        self.clips.trim_end.max(0.0)
    }

    fn toggle_playback(&mut self) {
        let total_dur = self.active_clip_duration();
        if self.clips.selected_path.is_none() || total_dur <= MIN_TRIM_GAP_SECS || self.clips.exporting.is_some() {
            return;
        }
        self.clips.playing = !self.clips.playing;
        self.player
            .set_playing(self.clips.playing, self.clips.trim_start, self.clips.trim_end);
    }

    fn pause_playback(&mut self) {
        if self.clips.playing {
            self.clips.playing = false;
            self.player
                .set_playing(false, self.clips.trim_start, self.clips.trim_end);
        }
    }

    fn set_in_to_playhead(&mut self) {
        let total_dur = self.active_clip_duration();
        if total_dur <= MIN_TRIM_GAP_SECS {
            return;
        }
        self.clips.trim_start = timeline::clamp_trim_start(
            self.clips.playhead,
            self.clips.trim_end,
            total_dur,
            MIN_TRIM_GAP_SECS,
        );
        self.player
            .update_loop_range(self.clips.trim_start, self.clips.trim_end);
    }

    fn set_out_to_playhead(&mut self) {
        let total_dur = self.active_clip_duration();
        if total_dur <= MIN_TRIM_GAP_SECS {
            return;
        }
        self.clips.trim_end = timeline::clamp_trim_end(
            self.clips.playhead,
            self.clips.trim_start,
            total_dur,
            MIN_TRIM_GAP_SECS,
        );
        self.player
            .update_loop_range(self.clips.trim_start, self.clips.trim_end);
    }

    fn start_export(&mut self, kind: ExportKind, ctx: &egui::Context) {
        if self.clips.exporting.is_some() {
            return;
        }
        let Some(input) = self.clips.selected_path.clone() else {
            return;
        };

        self.pause_playback();

        let start = self.clips.trim_start;
        let end = self.clips.trim_end;
        let suffix = match kind {
            ExportKind::Trim => "_trim",
            ExportKind::Discord => "_discord",
        };
        let label = match kind {
            ExportKind::Trim => "Trimming clip...".to_string(),
            ExportKind::Discord => "Compressing for Discord (<10 MB)...".to_string(),
        };
        let edit_dir = self.output_dir_path().join("Edit");
        let output =
            clips::derive_edit_output_path(&input, &edit_dir, &self.clips.export_name, suffix);

        self.clips.exporting = Some((label.clone(), 0.0));
        self.clips.last_export = None;
        self.clips.feedback = None;

        let tx = self.worker_tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let tx_prog = tx.clone();
            let repaint_prog = repaint.clone();
            let label_prog = label.clone();
            let mut on_progress = move |p: f32| {
                let _ = tx_prog.send(WorkerMsg::ExportProgress {
                    label: label_prog.clone(),
                    progress: p,
                });
                repaint_prog.request_repaint();
            };

            let result = match kind {
                ExportKind::Trim => clips::trim_clip(&input, &output, start, end, &mut on_progress),
                ExportKind::Discord => {
                    clips::compress_for_discord(&input, &output, start, end, &mut on_progress)
                }
            };
            let _ = tx.send(WorkerMsg::ExportFinished { kind, result });
            repaint.request_repaint();
        });
    }

    fn poll_player_events(&mut self, ctx: &egui::Context) {
        if let Some((path, frame)) = self.player.take_latest_frame() {
            if self.clips.selected_path.as_ref() == Some(&path) {
                let image = ColorImage::from_rgba_unmultiplied(
                    [frame.width, frame.height],
                    &frame.rgba,
                );
                let reuse = self
                    .clips
                    .preview_tex
                    .as_ref()
                    .is_some_and(|tex| tex.size() == [frame.width, frame.height]);
                if reuse {
                    if let Some(tex) = &mut self.clips.preview_tex {
                        tex.set(image, TextureOptions::LINEAR);
                    }
                } else {
                    self.clips.preview_tex = Some(ctx.load_texture(
                        "clip_preview_frame",
                        image,
                        TextureOptions::LINEAR,
                    ));
                }
                self.clips.preview_loading = false;
                self.clips.preview_error = None;
                if self.clips.timeline_drag == TimelineDrag::None {
                    self.clips.playhead = frame.timestamp_secs;
                }
            }
        }

        while let Some(ev) = self.player.try_recv() {
            match ev {
                PlayerEvent::FilmstripThumb {
                    path,
                    index,
                    total,
                    frame,
                } => {
                    if self.clips.selected_path.as_ref() == Some(&path)
                        && index < self.clips.filmstrip_thumbs.len()
                    {
                        let image = ColorImage::from_rgba_unmultiplied(
                            [frame.width, frame.height],
                            &frame.rgba,
                        );
                        let reuse = self.clips.filmstrip_thumbs[index]
                            .as_ref()
                            .is_some_and(|tex| tex.size() == [frame.width, frame.height]);
                        if reuse {
                            if let Some(tex) = &mut self.clips.filmstrip_thumbs[index] {
                                tex.set(image, TextureOptions::LINEAR);
                            }
                        } else {
                            self.clips.filmstrip_thumbs[index] = Some(ctx.load_texture(
                                format!("clip_filmstrip_{index}_{total}"),
                                image,
                                TextureOptions::LINEAR,
                            ));
                        }
                    }
                }
                PlayerEvent::Error { path, message } => {
                    if self.clips.selected_path.as_ref() == Some(&path) {
                        self.clips.preview_loading = false;
                        self.pause_playback();
                        self.clips.preview_error = Some(message);
                    }
                }
            }
        }
    }

    fn poll_worker_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.worker_rx.try_recv() {
            match msg {
                WorkerMsg::ScanFinished { seq, result } => {
                    if seq != self.clips.scan_seq {
                        continue;
                    }
                    self.clips.scanning = false;
                    match result {
                        Ok(entries) => {
                            let pending = self.clips.pending_select_path.take();
                            let still_exists = self.clips.selected_path.as_ref().is_some_and(|p| {
                                entries.iter().any(|e| &e.path == p)
                            });
                            self.clips.entries = entries;
                            if let Some(target_path) = pending {
                                if let Some(entry) = self
                                    .clips
                                    .entries
                                    .iter()
                                    .find(|e| e.path == target_path)
                                    .cloned()
                                {
                                    self.select_clip(entry.path, entry.duration_secs, ctx);
                                    continue;
                                }
                            }
                            if !still_exists {
                                if let Some(first) = self.clips.entries.first().cloned() {
                                    self.select_clip(first.path, first.duration_secs, ctx);
                                } else {
                                    self.clear_clip_selection();
                                }
                            }
                        }
                        Err(err) => {
                            self.clips.feedback = Some(Feedback::Error(err));
                        }
                    }
                }
                WorkerMsg::ProbeReady { path, result } => {
                    if self.clips.selected_path.as_ref() == Some(&path) {
                        match result {
                            Ok(meta) => {
                                let dur = meta.duration_secs.max(MIN_TRIM_GAP_SECS);
                                self.clips.trim_start = 0.0;
                                self.clips.trim_end = dur;
                                self.clips.selected_meta = Some(meta);
                                self.player.update_loop_range(0.0, dur);
                            }
                            Err(err) => {
                                self.clips.feedback = Some(Feedback::Error(err));
                            }
                        }
                    }
                }
                WorkerMsg::ExportProgress { label, progress } => {
                    self.clips.exporting = Some((label, progress));
                }
                WorkerMsg::ExportFinished { kind, result } => {
                    self.clips.exporting = None;
                    match result {
                        Ok(export) => {
                            self.clips.last_export = Some((kind, export));
                            if self.clips.folder_view == ClipFolderView::Edit {
                                self.start_clip_scan(ctx);
                            }
                        }
                        Err(err) => {
                            self.clips.feedback = Some(Feedback::Error(err));
                        }
                    }
                }
            }
        }
    }

    fn refresh_status_if_due(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_status_check);
        if elapsed >= self.next_check_interval {
            self.kripp_running = ipc::is_kripp_running();
            self.last_status_check = now;
            self.next_check_interval = STATUS_POLL_INTERVAL;
        }
        let remaining = self
            .next_check_interval
            .saturating_sub(now.saturating_duration_since(self.last_status_check));
        ctx.request_repaint_after(remaining.max(Duration::from_millis(50)));
    }

    fn schedule_fast_status_check(&mut self, ctx: &egui::Context) {
        self.last_status_check = Instant::now();
        self.next_check_interval = FAST_RECHECK_DELAY;
        ctx.request_repaint_after(FAST_RECHECK_DELAY);
    }

    fn handle_apply(&mut self) {
        let cfg = match self.form.to_config() {
            Ok(c) => c,
            Err(err) => {
                self.feedback = Some(Feedback::Error(err));
                return;
            }
        };

        if let Err(err) = cfg.save_atomic(&self.config_path) {
            self.feedback = Some(Feedback::Error(format!("Save failed: {err}")));
            return;
        }

        self.form.mark_saved(&cfg);
        self.kripp_running = ipc::is_kripp_running();
        self.last_status_check = Instant::now();

        if self.kripp_running {
            if ipc::send_reload() {
                self.feedback = Some(Feedback::Success("Saved & reloaded KRIPP".to_string()));
            } else {
                self.feedback = Some(Feedback::Info(
                    "Saved kripp.toml (reload signal missed)".to_string(),
                ));
            }
        } else {
            self.feedback = Some(Feedback::Success("Saved kripp.toml".to_string()));
        }
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("kropp_top_bar")
            .exact_height(36.0)
            .frame(
                egui::Frame::none()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(Margin::symmetric(12.0, 6.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(
                        RichText::new("KROPP")
                            .size(13.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    ui.add_space(4.0);
                    if preset_pill(ui, "Settings", self.active_tab == ActiveTab::Settings).clicked()
                    {
                        self.switch_tab(ctx, ActiveTab::Settings);
                    }
                    if preset_pill(ui, "Clips", self.active_tab == ActiveTab::Clips).clicked() {
                        self.switch_tab(ctx, ActiveTab::Clips);
                    }

                    ui.add_space(4.0);
                    ui.label(RichText::new("|").color(BORDER));
                    ui.add_space(4.0);

                    // Crisp 7px status dot
                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::new(8.0, 8.0), egui::Sense::hover());
                    let dot_color = if self.kripp_running {
                        STATUS_RUNNING
                    } else {
                        STATUS_STOPPED
                    };
                    ui.painter().circle_filled(dot_rect.center(), 3.5, dot_color);

                    let status_text = if self.kripp_running {
                        "RUNNING"
                    } else {
                        "STOPPED"
                    };
                    let status_color = if self.kripp_running {
                        TEXT_PRIMARY
                    } else {
                        TEXT_MUTED
                    };
                    ui.label(
                        RichText::new(status_text)
                            .size(10.5)
                            .strong()
                            .color(status_color),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        if flat_button(ui, "Save Now", false, self.kripp_running).clicked() {
                            if ipc::send_save_clip() {
                                self.feedback =
                                    Some(Feedback::Success("Save clip requested".to_string()));
                            } else {
                                self.kripp_running = false;
                                self.feedback =
                                    Some(Feedback::Error("KRIPP is not running".to_string()));
                            }
                        }

                        if self.kripp_running {
                            if flat_button(ui, "Stop", false, true).clicked() {
                                if ipc::send_quit() {
                                    self.feedback =
                                        Some(Feedback::Info("Stopping KRIPP...".to_string()));
                                    self.schedule_fast_status_check(ctx);
                                } else {
                                    self.kripp_running = false;
                                }
                            }
                        } else if flat_button(ui, "Start", true, true).clicked() {
                            match ipc::launch_sibling_exe("kripp.exe") {
                                Ok(()) => {
                                    self.feedback =
                                        Some(Feedback::Info("Starting KRIPP...".to_string()));
                                    self.schedule_fast_status_check(ctx);
                                }
                                Err(err) => {
                                    self.feedback =
                                        Some(Feedback::Error(format!("Start failed: {err}")));
                                }
                            }
                        }
                    });
                });
            });
    }

    fn render_settings_bottom_bar(&mut self, ctx: &egui::Context) {
        let dirty = self.form.is_dirty();

        egui::TopBottomPanel::bottom("kropp_bottom_bar")
            .exact_height(36.0)
            .frame(
                egui::Frame::none()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(Margin::symmetric(12.0, 6.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if flat_button(ui, "Reset", false, true).clicked() {
                        self.form.reset_to_defaults();
                        self.feedback = Some(Feedback::Info(
                            "Defaults loaded (click Apply to save)".to_string(),
                        ));
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if flat_button(ui, "Apply", true, true).clicked() {
                            self.handle_apply();
                        }

                        ui.add_space(6.0);

                        let (msg, color) = match &self.feedback {
                            Some(Feedback::Error(e)) => (e.as_str(), ERROR),
                            Some(Feedback::Success(s)) if !dirty => (s.as_str(), STATUS_RUNNING),
                            Some(Feedback::Info(s)) => (s.as_str(), TEXT_MUTED),
                            _ if dirty => ("Unsaved changes", ACCENT),
                            _ => ("Ready", TEXT_MUTED),
                        };
                        ui.add(
                            egui::Label::new(RichText::new(msg).size(11.0).color(color))
                                .truncate(),
                        );
                    });
                });
            });
    }

    fn render_clips_bottom_bar(&mut self, ctx: &egui::Context) {
        let can_export = self.clips.selected_path.is_some()
            && self.clips.selected_meta.is_some()
            && self.clips.exporting.is_none();
        let can_copy_selected =
            self.clips.selected_path.is_some() && self.clips.exporting.is_none();
        let edit_dir = self.output_dir_path().join("Edit");
        let mut jump_to_edit_path: Option<PathBuf> = None;

        egui::TopBottomPanel::bottom("kropp_clips_bottom_bar")
            .exact_height(40.0)
            .frame(
                egui::Frame::none()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(Margin::symmetric(12.0, 6.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    muted_unit(ui, "Name");
                    ui.add_enabled_ui(
                        self.clips.selected_path.is_some() && self.clips.exporting.is_none(),
                        |ui| {
                            text_input(ui, &mut self.clips.export_name, 160.0)
                                .on_hover_text("Output filename saved to Edit\\ (.mp4)");
                        },
                    );

                    if flat_button(ui, "Trim", false, can_export).clicked() {
                        self.start_export(ExportKind::Trim, ctx);
                    }
                    if flat_button(ui, "Discord (<10MB)", true, can_export).clicked() {
                        self.start_export(ExportKind::Discord, ctx);
                    }
                    if flat_button(ui, "Copy File", false, can_copy_selected)
                        .on_hover_text("Copy selected clip to clipboard (Ctrl+V in Discord)")
                        .clicked()
                    {
                        if let Some(sel) = self.clips.selected_path.clone() {
                            match win_dialog::copy_file_to_clipboard(&sel) {
                                Ok(()) => {
                                    self.clips.last_export = None;
                                    self.clips.feedback = Some(Feedback::Success(
                                        "Copied to clipboard — Ctrl+V in Discord".to_string(),
                                    ));
                                }
                                Err(err) => {
                                    self.clips.last_export = None;
                                    self.clips.feedback = Some(Feedback::Error(err));
                                }
                            }
                        }
                    }
                    if flat_button(ui, "Edit Folder", false, true)
                        .on_hover_text("Open Edit output folder in Explorer")
                        .clicked()
                    {
                        if let Err(err) = std::fs::create_dir_all(&edit_dir)
                            .map_err(|e| format!("Failed to create Edit folder: {e}"))
                            .and_then(|()| win_dialog::open_folder(&edit_dir))
                        {
                            self.clips.feedback = Some(Feedback::Error(err));
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some((ref label, progress)) = self.clips.exporting {
                            let pct = (progress * 100.0).round() as u32;
                            ui.add(
                                egui::ProgressBar::new(progress)
                                    .desired_width(96.0)
                                    .desired_height(14.0),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{label} {pct}%"))
                                        .size(11.0)
                                        .color(ACCENT),
                                )
                                .truncate(),
                            );
                        } else if let Some((kind, export)) = self.clips.last_export.clone() {
                            if flat_button(ui, "Copy File", true, true)
                                .on_hover_text("Copy exported file to clipboard (Ctrl+V in Discord)")
                                .clicked()
                            {
                                match win_dialog::copy_file_to_clipboard(&export.output_path) {
                                    Ok(()) => {
                                        self.clips.feedback = Some(Feedback::Success(
                                            "Copied to clipboard — Ctrl+V in Discord".to_string(),
                                        ));
                                    }
                                    Err(err) => {
                                        self.clips.feedback = Some(Feedback::Error(err));
                                    }
                                }
                            }
                            if self.clips.folder_view != ClipFolderView::Edit
                                && flat_button(ui, "View Edit", false, true)
                                    .on_hover_text("Browse Edit folder and select exported clip")
                                    .clicked()
                            {
                                jump_to_edit_path = Some(export.output_path.clone());
                            }
                            let name = export
                                .output_path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("output.mp4");
                            let size_str = clips::format_mb(export.size_bytes);
                            let ok_color = if kind == ExportKind::Discord
                                && export.size_bytes >= DISCORD_LIMIT_BYTES
                            {
                                ERROR
                            } else {
                                STATUS_RUNNING
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{name} ({size_str})"))
                                        .size(11.0)
                                        .color(ok_color),
                                )
                                .truncate(),
                            );
                        } else if let Some(fb) = &self.clips.feedback {
                            let (msg, color) = match fb {
                                Feedback::Error(e) => (e.as_str(), ERROR),
                                Feedback::Success(s) => (s.as_str(), STATUS_RUNNING),
                                Feedback::Info(s) => (s.as_str(), TEXT_MUTED),
                            };
                            ui.add(
                                egui::Label::new(RichText::new(msg).size(11.0).color(color))
                                    .truncate(),
                            );
                        } else {
                            ui.label(
                                RichText::new("Select a clip to trim or compress")
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        }
                    });
                });
            });

        if let Some(path) = jump_to_edit_path {
            self.switch_folder_view(ClipFolderView::Edit, Some(path), ctx);
        }
    }

    fn render_video_section(&mut self, ui: &mut egui::Ui) {
        section_card(ui, "VIDEO", |ui| {
            let cur_res = self.form.current_resolution();
            field_row(ui, "Resolution", |ui| {
                for &(w, h, label) in RESOLUTION_PRESETS {
                    let selected = cur_res == Some((w, h));
                    if preset_pill(ui, label, selected).clicked() {
                        self.form.set_resolution(w, h);
                        self.feedback = None;
                    }
                }
                ui.add_space(4.0);
                if text_input(ui, &mut self.form.width, 48.0).changed() {
                    self.feedback = None;
                }
                muted_unit(ui, "x");
                if text_input(ui, &mut self.form.height, 48.0).changed() {
                    self.feedback = None;
                }
            });

            let cur_fps = self.form.current_fps();
            field_row(ui, "Frame Rate", |ui| {
                for &fps in FPS_PRESETS {
                    let selected = cur_fps == Some(fps);
                    if preset_pill(ui, &fps.to_string(), selected).clicked() {
                        self.form.set_fps(fps);
                        self.feedback = None;
                    }
                }
                ui.add_space(4.0);
                if text_input(ui, &mut self.form.fps, 44.0).changed() {
                    self.feedback = None;
                }
                muted_unit(ui, "fps");
            });

            field_row(ui, "Bitrate", |ui| {
                if text_input(ui, &mut self.form.bitrate_mbps, 44.0).changed() {
                    self.feedback = None;
                }
                muted_unit(ui, "Mbps");

                ui.add_space(10.0);
                muted_unit(ui, "GOP");
                if text_input(ui, &mut self.form.gop_secs, 32.0).changed() {
                    self.feedback = None;
                }
                muted_unit(ui, "s");

                ui.add_space(10.0);
                muted_unit(ui, "Monitor");
                if text_input(ui, &mut self.form.monitor_index, 32.0).changed() {
                    self.feedback = None;
                }
            });
        });
    }

    fn render_buffer_output_section(&mut self, ui: &mut egui::Ui) {
        section_card(ui, "BUFFER & OUTPUT", |ui| {
            let cur_dur = self.form.current_duration();
            field_row(ui, "Replay", |ui| {
                for &secs in DURATION_PRESETS {
                    let selected = cur_dur == Some(secs);
                    if preset_pill(ui, &format!("{secs}s"), selected).clicked() {
                        self.form.set_duration(secs);
                        self.feedback = None;
                    }
                }
                ui.add_space(4.0);
                if text_input(ui, &mut self.form.duration_secs, 44.0).changed() {
                    self.feedback = None;
                }
                muted_unit(ui, "sec");
            });

            field_row(ui, "Output Dir", |ui| {
                let btn_space = 82.0;
                let input_w = (ui.available_width() - btn_space).max(120.0);
                if text_input(ui, &mut self.form.output_dir, input_w).changed() {
                    self.feedback = None;
                }
                if flat_button(ui, "...", false, true)
                    .on_hover_text("Browse folder")
                    .clicked()
                {
                    let initial = Path::new(self.form.output_dir.trim());
                    if let Some(picked) = win_dialog::pick_folder(Some(initial)) {
                        self.form.output_dir = picked.to_string_lossy().into_owned();
                        self.feedback = None;
                    }
                }
                if flat_button(ui, "Open", false, true).clicked() {
                    if let Err(err) = win_dialog::open_folder(Path::new(self.form.output_dir.trim()))
                    {
                        self.feedback = Some(Feedback::Error(err));
                    }
                }
            });

            field_row(ui, "Prefix", |ui| {
                if text_input(ui, &mut self.form.filename_prefix, 132.0).changed() {
                    self.feedback = None;
                }
                ui.label(
                    RichText::new("_YYYYMMDD_HHMMSS.mp4")
                        .size(10.5)
                        .monospace()
                        .color(STATUS_STOPPED),
                );
            });
        });
    }

    fn render_hotkey_section(&mut self, ui: &mut egui::Ui) {
        section_card(ui, "HOTKEY", |ui| {
            field_row(ui, "Modifiers", |ui| {
                if preset_pill(ui, "Alt", self.form.mod_alt).clicked() {
                    self.form.mod_alt = !self.form.mod_alt;
                    self.feedback = None;
                }
                if preset_pill(ui, "Ctrl", self.form.mod_ctrl).clicked() {
                    self.form.mod_ctrl = !self.form.mod_ctrl;
                    self.feedback = None;
                }
                if preset_pill(ui, "Shift", self.form.mod_shift).clicked() {
                    self.form.mod_shift = !self.form.mod_shift;
                    self.feedback = None;
                }
                if preset_pill(ui, "Win", self.form.mod_win).clicked() {
                    self.form.mod_win = !self.form.mod_win;
                    self.feedback = None;
                }
            });

            field_row(ui, "Key", |ui| {
                if text_input(ui, &mut self.form.hotkey_key, 84.0).changed() {
                    self.feedback = None;
                }
                ui.add_space(6.0);
                match self.form.hotkey_preview() {
                    Ok(preview) => {
                        ui.label(
                            RichText::new(preview)
                                .size(11.5)
                                .monospace()
                                .color(ACCENT),
                        );
                    }
                    Err(err) => {
                        ui.add(
                            egui::Label::new(RichText::new(err).size(10.5).color(ERROR)).truncate(),
                        );
                    }
                }
            });
        });
    }

    fn selected_mic_label(&self) -> String {
        match &self.form.mic_device_id {
            None => "Default (System)".to_string(),
            Some(id) => self
                .mic_devices
                .iter()
                .find(|d| &d.id == id)
                .map(|d| d.name.clone())
                .unwrap_or_else(|| "Disconnected Device".to_string()),
        }
    }

    fn render_audio_notify_section(&mut self, ui: &mut egui::Ui) {
        section_card(ui, "AUDIO & NOTIFY", |ui| {
            // Audio enabled + bitrate
            field_row(ui, "Audio", |ui| {
                if ui
                    .checkbox(&mut self.form.audio_enabled, "Enabled")
                    .changed()
                {
                    self.feedback = None;
                }
                ui.add_space(8.0);
                ui.add_enabled_ui(self.form.audio_enabled, |ui| {
                    for &kbps in AUDIO_BITRATE_PRESETS_KBPS {
                        let selected = self.form.audio_bitrate_kbps == kbps;
                        if preset_pill(ui, &kbps.to_string(), selected).clicked() {
                            self.form.audio_bitrate_kbps = kbps;
                            self.feedback = None;
                        }
                    }
                    muted_unit(ui, "kbps");
                });
            });

            // Sample rate
            field_row(ui, "Sample Rate", |ui| {
                ui.add_enabled_ui(self.form.audio_enabled, |ui| {
                    for &hz in AUDIO_SAMPLE_RATES {
                        let selected = self.form.audio_sample_rate == hz;
                        if preset_pill(ui, &format!("{hz} Hz"), selected).clicked() {
                            self.form.audio_sample_rate = hz;
                            self.feedback = None;
                        }
                    }
                });
            });

            // Microphone enabled
            field_row(ui, "Mic", |ui| {
                ui.add_enabled_ui(self.form.audio_enabled, |ui| {
                    if ui
                        .checkbox(&mut self.form.mic_enabled, "Enabled")
                        .changed()
                    {
                        self.feedback = None;
                    }
                });
            });

            // Microphone device selector + Refresh
            let mic_controls_enabled = self.form.audio_enabled && self.form.mic_enabled;
            let mut refresh_clicked = false;
            field_row(ui, "Mic Device", |ui| {
                let combo_w = (ui.available_width() - 68.0).max(160.0);
                let selected_label = self.selected_mic_label();

                ui.add_enabled_ui(mic_controls_enabled, |ui| {
                    egui::ComboBox::from_id_salt("mic_device_combo")
                        .width(combo_w)
                        .selected_text(
                            RichText::new(selected_label)
                                .size(11.5)
                                .color(TEXT_PRIMARY),
                        )
                        .show_ui(ui, |ui| {
                            let is_default = self.form.mic_device_id.is_none();
                            if ui
                                .selectable_label(is_default, "Default (System)")
                                .clicked()
                            {
                                self.form.mic_device_id = None;
                                self.feedback = None;
                            }
                            for dev in &self.mic_devices {
                                let label = if dev.is_default {
                                    format!("{} (Default)", dev.name)
                                } else {
                                    dev.name.clone()
                                };
                                let selected =
                                    self.form.mic_device_id.as_deref() == Some(dev.id.as_str());
                                if ui.selectable_label(selected, label).clicked() {
                                    self.form.mic_device_id = Some(dev.id.clone());
                                    self.feedback = None;
                                }
                            }
                        });
                });

                if flat_button(ui, "Refresh", false, self.form.audio_enabled).clicked() {
                    refresh_clicked = true;
                }
            });
            if refresh_clicked {
                self.refresh_mic_devices();
            }

            // Microphone gain slider (0%..200%)
            field_row(ui, "Mic Gain", |ui| {
                ui.add_enabled_ui(mic_controls_enabled, |ui| {
                    if ui
                        .add(
                            egui::Slider::new(&mut self.form.mic_volume, 0.0..=2.0)
                                .show_value(false)
                                .step_by(0.01),
                        )
                        .changed()
                    {
                        self.feedback = None;
                    }
                    let pct = (self.form.mic_volume * 100.0).round() as u32;
                    ui.label(
                        RichText::new(format!("{pct:>3}%"))
                            .size(11.0)
                            .monospace()
                            .color(TEXT_MUTED),
                    );
                });
            });

            // Save chime + volume slider
            field_row(ui, "Save Chime", |ui| {
                if ui
                    .checkbox(&mut self.form.chime_enabled, "Enabled")
                    .changed()
                {
                    self.feedback = None;
                }
                ui.add_space(8.0);
                ui.add_enabled_ui(self.form.chime_enabled, |ui| {
                    if ui
                        .add(
                            egui::Slider::new(&mut self.form.chime_volume, 0.0..=1.0)
                                .show_value(false)
                                .step_by(0.01),
                        )
                        .changed()
                    {
                        self.feedback = None;
                    }
                    let pct = (self.form.chime_volume * 100.0).round() as u32;
                    ui.label(
                        RichText::new(format!("{pct:>3}%"))
                            .size(11.0)
                            .monospace()
                            .color(TEXT_MUTED),
                    );
                });
            });
        });
    }

    fn render_clips_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let total_avail = ui.available_size();
        let pane_h = total_avail.y.max(460.0);
        let right_w = (total_avail.x - LEFT_PANE_WIDTH - 10.0).max(400.0);

        let mut clicked_clip: Option<(PathBuf, Option<f64>)> = None;
        let mut switch_folder: Option<ClipFolderView> = None;
        let mut trigger_refresh = false;
        let mut trigger_delete = false;
        let mut trigger_toggle_play = false;
        let mut trigger_set_in = false;
        let mut trigger_set_out = false;
        let mut seek_request: Option<f64> = None;
        let mut loop_range_changed = false;

        let selected_path_clone = self.clips.selected_path.clone();
        let active_dir = self.active_clips_dir();
        let folder_view = self.clips.folder_view;
        let total_dur = self.active_clip_duration();
        let controls_enabled =
            selected_path_clone.is_some() && total_dur > MIN_TRIM_GAP_SECS && self.clips.exporting.is_none();

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;

            // === LEFT PANE: Compact Scrollable Clip Browser (~240px) ===
            ui.allocate_ui_with_layout(
                Vec2::new(LEFT_PANE_WIDTH, pane_h),
                Layout::top_down(Align::Min),
                |ui| {
                    egui::Frame::none()
                        .fill(SURFACE)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .rounding(RADIUS)
                        .inner_margin(Margin::symmetric(8.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_width(LEFT_PANE_WIDTH - 16.0);
                            ui.set_min_height((pane_h - 16.0).max(200.0));
                            ui.spacing_mut().item_spacing.y = 6.0;

                            // Folder toggle pill bar ([Clips] | [Edit]) + count
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                if preset_pill(ui, "Clips", folder_view == ClipFolderView::Clips)
                                    .clicked()
                                {
                                    switch_folder = Some(ClipFolderView::Clips);
                                }
                                if preset_pill(ui, "Edit", folder_view == ClipFolderView::Edit)
                                    .clicked()
                                {
                                    switch_folder = Some(ClipFolderView::Edit);
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let count_str = if self.clips.scanning {
                                        "Scanning...".to_string()
                                    } else {
                                        format!("{}", self.clips.entries.len())
                                    };
                                    ui.label(
                                        RichText::new(count_str)
                                            .size(10.5)
                                            .monospace()
                                            .color(TEXT_MUTED),
                                    );
                                });
                            });

                            // Action row: Refresh, Open Folder, Delete
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                if flat_button(ui, "Refresh", false, !self.clips.scanning).clicked()
                                {
                                    trigger_refresh = true;
                                }
                                let folder_tip = match folder_view {
                                    ClipFolderView::Clips => "Open Clips folder in Explorer",
                                    ClipFolderView::Edit => "Open Edit folder in Explorer",
                                };
                                if flat_button(ui, "Folder", false, true)
                                    .on_hover_text(folder_tip)
                                    .clicked()
                                {
                                    let open_res = if folder_view == ClipFolderView::Edit {
                                        std::fs::create_dir_all(&active_dir)
                                            .map_err(|e| {
                                                format!("Failed to create Edit folder: {e}")
                                            })
                                            .and_then(|()| win_dialog::open_folder(&active_dir))
                                    } else {
                                        win_dialog::open_folder(&active_dir)
                                    };
                                    if let Err(err) = open_res {
                                        self.clips.feedback = Some(Feedback::Error(err));
                                    }
                                }
                                let can_delete =
                                    selected_path_clone.is_some() && self.clips.exporting.is_none();
                                if flat_button(ui, "Delete", false, can_delete).clicked() {
                                    trigger_delete = true;
                                }
                            });

                            // Scrollable clip list filling remaining left-pane height
                            let list_h = (ui.available_height() - 2.0).max(160.0);
                            egui::Frame::none()
                                .fill(BG)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .rounding(RADIUS)
                                .inner_margin(Margin::symmetric(4.0, 4.0))
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .id_salt("clips_list_scroll")
                                        .max_height((list_h - 8.0).max(120.0))
                                        .min_scrolled_height((list_h - 8.0).max(120.0))
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            if self.clips.entries.is_empty() {
                                                ui.add_space(48.0);
                                                ui.vertical_centered(|ui| {
                                                    let empty_msg = if self.clips.scanning {
                                                        "Scanning clips..."
                                                    } else if folder_view == ClipFolderView::Edit {
                                                        "No edited clips yet"
                                                    } else {
                                                        "No .mp4 clips found"
                                                    };
                                                    ui.label(
                                                        RichText::new(empty_msg)
                                                            .size(11.0)
                                                            .color(TEXT_MUTED),
                                                    );
                                                });
                                            } else {
                                                ui.spacing_mut().item_spacing.y = 3.0;
                                                for entry in &self.clips.entries {
                                                    let is_selected = selected_path_clone.as_ref()
                                                        == Some(&entry.path);
                                                    let row_fill = if is_selected {
                                                        ACCENT_FILL
                                                    } else {
                                                        Color32::TRANSPARENT
                                                    };
                                                    let row_stroke = if is_selected {
                                                        Stroke::new(1.0_f32, ACCENT)
                                                    } else {
                                                        Stroke::NONE
                                                    };

                                                    let resp = egui::Frame::none()
                                                        .fill(row_fill)
                                                        .stroke(row_stroke)
                                                        .rounding(RADIUS)
                                                        .inner_margin(Margin::symmetric(6.0, 4.0))
                                                        .show(ui, |ui| {
                                                            ui.set_width(ui.available_width());
                                                            ui.spacing_mut().item_spacing.y = 1.0;
                                                            let name_color = if is_selected {
                                                                ACCENT
                                                            } else {
                                                                TEXT_PRIMARY
                                                            };
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(&entry.file_name)
                                                                        .size(11.0)
                                                                        .color(name_color),
                                                                )
                                                                .truncate(),
                                                            );
                                                            ui.horizontal(|ui| {
                                                                let dur_str = entry
                                                                    .duration_secs
                                                                    .map(clips::format_duration)
                                                                    .unwrap_or_else(|| {
                                                                        "--".to_string()
                                                                    });
                                                                ui.label(
                                                                    RichText::new(dur_str)
                                                                        .size(10.0)
                                                                        .monospace()
                                                                        .color(STATUS_STOPPED),
                                                                );
                                                                ui.with_layout(
                                                                    Layout::right_to_left(
                                                                        Align::Center,
                                                                    ),
                                                                    |ui| {
                                                                        ui.label(
                                                                            RichText::new(
                                                                                clips::format_mb(
                                                                                    entry
                                                                                        .size_bytes,
                                                                                ),
                                                                            )
                                                                            .size(10.0)
                                                                            .monospace()
                                                                            .color(TEXT_MUTED),
                                                                        );
                                                                    },
                                                                );
                                                            });
                                                        })
                                                        .response
                                                        .interact(Sense::click());

                                                    if resp.hovered() && !is_selected {
                                                        ui.painter().rect_stroke(
                                                            resp.rect,
                                                            RADIUS,
                                                            Stroke::new(1.0_f32, SURFACE_HOVER),
                                                        );
                                                    }
                                                    if resp.clicked() {
                                                        clicked_clip = Some((
                                                            entry.path.clone(),
                                                            entry.duration_secs,
                                                        ));
                                                    }
                                                }
                                            }
                                        });
                                });
                        });
                },
            );

            // === RIGHT PANE: Large 16:9 Preview + Transport Bar + Visual Timeline ===
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, pane_h),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;

                    // 1. Large 16:9 Live Video Preview Canvas
                    let video_h = (pane_h - 178.0).clamp(240.0, 396.0);
                    egui::Frame::none()
                        .fill(VIDEO_CANVAS_BG)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .rounding(RADIUS)
                        .show(ui, |ui| {
                            let box_size = Vec2::new((right_w - 2.0).max(200.0), video_h);
                            let (rect, resp) = ui.allocate_exact_size(box_size, Sense::click());

                            if resp.clicked() && controls_enabled {
                                trigger_toggle_play = true;
                            }
                            if resp.hovered() && controls_enabled {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }

                            let painter = ui.painter();
                            if let Some(tex) = &self.clips.preview_tex {
                                let tex_size = tex.size_vec2();
                                let scale = (box_size.x / tex_size.x.max(1.0))
                                    .min(box_size.y / tex_size.y.max(1.0));
                                let draw_size = tex_size * scale;
                                let draw_rect = Rect::from_center_size(rect.center(), draw_size);
                                painter.image(
                                    tex.id(),
                                    draw_rect,
                                    Rect::from_min_max(
                                        Pos2::new(0.0, 0.0),
                                        Pos2::new(1.0, 1.0),
                                    ),
                                    Color32::WHITE,
                                );
                            } else {
                                let (msg, color) = if self.clips.selected_path.is_none() {
                                    ("No clip selected", TEXT_MUTED)
                                } else if self.clips.preview_loading {
                                    ("Decoding preview...", TEXT_MUTED)
                                } else if let Some(err) = &self.clips.preview_error {
                                    (err.as_str(), ERROR)
                                } else {
                                    ("Preview unavailable", TEXT_MUTED)
                                };
                                painter.text(
                                    rect.center(),
                                    Align2::CENTER_CENTER,
                                    msg,
                                    FontId::proportional(12.0),
                                    color,
                                );
                            }

                            // Top-right live timestamp overlay pill (e.g. 00:12.4 / 00:30.3)
                            if selected_path_clone.is_some() && total_dur > 0.0 {
                                let stamp = format!(
                                    "{} / {}",
                                    clips::format_timestamp(self.clips.playhead),
                                    clips::format_timestamp(total_dur)
                                );
                                let font = FontId::monospace(11.0);
                                let galley =
                                    painter.layout_no_wrap(stamp, font, TEXT_PRIMARY);
                                let pad = Vec2::new(8.0, 4.0);
                                let pill_size = galley.size() + pad * 2.0;
                                let pill_rect = Rect::from_min_size(
                                    Pos2::new(
                                        rect.right() - pill_size.x - 10.0,
                                        rect.top() + 10.0,
                                    ),
                                    pill_size,
                                );
                                painter.rect_filled(
                                    pill_rect,
                                    Rounding::same(3.0),
                                    OVERLAY_PILL_BG,
                                );
                                painter.rect_stroke(
                                    pill_rect,
                                    Rounding::same(3.0),
                                    Stroke::new(1.0_f32, BORDER),
                                );
                                painter.galley(pill_rect.min + pad, galley, TEXT_PRIMARY);
                            }
                        });

                    // 2. Transport Bar + Fine Trim Controls + Discord Estimate
                    egui::Frame::none()
                        .fill(SURFACE)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .rounding(RADIUS)
                        .inner_margin(Margin::symmetric(10.0, 7.0))
                        .show(ui, |ui| {
                            ui.set_width((right_w - 20.0).max(200.0));
                            ui.spacing_mut().item_spacing.y = 5.0;

                            // Row 1: Play/Pause, Set In/Out, fine Start/End tweaks, Selected duration
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let play_label = if self.clips.playing {
                                    "Pause"
                                } else {
                                    "Play"
                                };
                                if flat_button(
                                    ui,
                                    play_label,
                                    self.clips.playing,
                                    controls_enabled,
                                )
                                .on_hover_text("Toggle playback (Space)")
                                .clicked()
                                {
                                    trigger_toggle_play = true;
                                }

                                if flat_button(ui, "Set In (I)", false, controls_enabled)
                                    .on_hover_text("Set trim start to playhead (I)")
                                    .clicked()
                                {
                                    trigger_set_in = true;
                                }
                                if flat_button(ui, "Set Out (O)", false, controls_enabled)
                                    .on_hover_text("Set trim end to playhead (O)")
                                    .clicked()
                                {
                                    trigger_set_out = true;
                                }

                                ui.label(RichText::new("|").color(BORDER));

                                let max_dur = total_dur.max(MIN_TRIM_GAP_SECS);
                                ui.add_enabled_ui(controls_enabled, |ui| {
                                    muted_unit(ui, "Start");
                                    let max_start = (max_dur - MIN_TRIM_GAP_SECS).max(0.0);
                                    let s_resp = ui.add_sized(
                                        [56.0, 22.0],
                                        egui::DragValue::new(&mut self.clips.trim_start)
                                            .range(0.0..=max_start)
                                            .speed(0.1)
                                            .fixed_decimals(1)
                                            .suffix("s"),
                                    );
                                    if s_resp.changed() {
                                        if self.clips.trim_end
                                            < self.clips.trim_start + MIN_TRIM_GAP_SECS
                                        {
                                            self.clips.trim_end =
                                                (self.clips.trim_start + MIN_TRIM_GAP_SECS)
                                                    .min(max_dur);
                                        }
                                        self.clips.playhead = self.clips.trim_start;
                                        seek_request = Some(self.clips.trim_start);
                                        loop_range_changed = true;
                                    }

                                    muted_unit(ui, "End");
                                    let min_end = MIN_TRIM_GAP_SECS.min(max_dur);
                                    let e_resp = ui.add_sized(
                                        [56.0, 22.0],
                                        egui::DragValue::new(&mut self.clips.trim_end)
                                            .range(min_end..=max_dur)
                                            .speed(0.1)
                                            .fixed_decimals(1)
                                            .suffix("s"),
                                    );
                                    if e_resp.changed() {
                                        if self.clips.trim_start
                                            > self.clips.trim_end - MIN_TRIM_GAP_SECS
                                        {
                                            self.clips.trim_start =
                                                (self.clips.trim_end - MIN_TRIM_GAP_SECS).max(0.0);
                                        }
                                        self.clips.playhead = self.clips.trim_end;
                                        seek_request = Some(self.clips.trim_end);
                                        loop_range_changed = true;
                                    }
                                });

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let sel_dur =
                                        (self.clips.trim_end - self.clips.trim_start).max(0.0);
                                    ui.label(
                                        RichText::new(format!("Selected: {sel_dur:.1}s"))
                                            .size(11.0)
                                            .monospace()
                                            .color(ACCENT),
                                    );
                                });
                            });

                            // Row 2: Source metadata on left + Discord target estimate on right
                            ui.horizontal(|ui| {
                                if let Some(meta) = &self.clips.selected_meta {
                                    let fps = (meta.fps_num as f64 / meta.fps_den.max(1) as f64)
                                        .round() as u32;
                                    ui.label(
                                        RichText::new(format!(
                                            "{}x{} · {}fps",
                                            meta.width, meta.height, fps
                                        ))
                                        .size(10.5)
                                        .monospace()
                                        .color(TEXT_MUTED),
                                    );

                                    let sel_dur =
                                        (self.clips.trim_end - self.clips.trim_start).max(0.0);
                                    let plan = clips::compute_discord_plan(
                                        meta.width,
                                        meta.height,
                                        fps.max(1),
                                        sel_dur,
                                        meta.has_audio,
                                    );
                                    let mbps = plan.video_bitrate_bps as f64 / 1_000_000.0;
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{}x{} {}fps @ {:.1} Mbps (~{})",
                                                plan.width,
                                                plan.height,
                                                plan.target_fps,
                                                mbps,
                                                clips::format_mb(plan.projected_size_bytes)
                                            ))
                                            .size(10.5)
                                            .monospace()
                                            .color(TEXT_MUTED),
                                        );
                                    });
                                } else {
                                    ui.label(
                                        RichText::new(if selected_path_clone.is_some() {
                                            "Reading clip metadata..."
                                        } else {
                                            "Select a clip on the left to preview & trim"
                                        })
                                        .size(10.5)
                                        .color(TEXT_MUTED),
                                    );
                                }
                            });
                        });

                    // 3. Visual Interactive Timeline Widget (8 filmstrip thumbs + handles + playhead)
                    egui::Frame::none()
                        .fill(SURFACE)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .rounding(RADIUS)
                        .inner_margin(Margin::symmetric(8.0, 6.0))
                        .show(ui, |ui| {
                            ui.set_width((right_w - 16.0).max(200.0));
                            let tl = timeline::render_timeline(
                                ui,
                                total_dur,
                                &mut self.clips.trim_start,
                                &mut self.clips.trim_end,
                                &mut self.clips.playhead,
                                &self.clips.filmstrip_thumbs,
                                &mut self.clips.timeline_drag,
                                controls_enabled,
                            );
                            if tl.trim_changed {
                                loop_range_changed = true;
                            }
                            if let Some(t) = tl.seek_to {
                                seek_request = Some(t);
                            }
                        });
                },
            );
        });

        // Apply deferred actions cleanly outside UI closures.
        if let Some(view) = switch_folder {
            self.switch_folder_view(view, None, ctx);
        }
        if trigger_refresh {
            self.start_clip_scan(ctx);
        }
        if trigger_delete {
            if let Some(p) = self.clips.selected_path.take() {
                self.clips.playing = false;
                self.player.close();
                match std::fs::remove_file(&p) {
                    Ok(()) => {
                        self.clips.selected_meta = None;
                        self.clips.export_name.clear();
                        self.clips.preview_tex = None;
                        self.clips.filmstrip_thumbs = vec![None; FILMSTRIP_COUNT];
                        self.clips.last_export = None;
                        self.clips.feedback = Some(Feedback::Info("Clip deleted".to_string()));
                        self.start_clip_scan(ctx);
                    }
                    Err(err) => {
                        self.clips.selected_path = Some(p.clone());
                        self.player.open(p, PREVIEW_MAX_W, PREVIEW_MAX_H);
                        self.clips.feedback =
                            Some(Feedback::Error(format!("Delete failed: {err}")));
                    }
                }
            }
        }
        if let Some((path, dur)) = clicked_clip {
            self.select_clip(path, dur, ctx);
        }
        if trigger_toggle_play {
            self.toggle_playback();
        }
        if trigger_set_in {
            self.set_in_to_playhead();
        }
        if trigger_set_out {
            self.set_out_to_playhead();
        }
        if loop_range_changed {
            self.player
                .update_loop_range(self.clips.trim_start, self.clips.trim_end);
        }
        if let Some(t) = seek_request {
            self.pause_playback();
            self.player.seek(t);
        }
    }
}

impl eframe::App for KroppApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.refresh_status_if_due(ctx);
        self.poll_worker_messages(ctx);
        self.poll_player_events(ctx);

        // Keyboard shortcuts
        if self.active_tab == ActiveTab::Settings
            && ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::S))
        {
            self.handle_apply();
        } else if self.active_tab == ActiveTab::Clips && !ctx.wants_keyboard_input() {
            let (space, key_i, key_o) = ctx.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Space),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::I),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::O),
                )
            });
            if space {
                self.toggle_playback();
            }
            if key_i {
                self.set_in_to_playhead();
            }
            if key_o {
                self.set_out_to_playhead();
            }
        }

        self.render_top_bar(ctx);
        match self.active_tab {
            ActiveTab::Settings => self.render_settings_bottom_bar(ctx),
            ActiveTab::Clips => self.render_clips_bottom_bar(ctx),
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| match self.active_tab {
                ActiveTab::Settings => {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            self.render_video_section(ui);
                            self.render_buffer_output_section(ui);
                            self.render_hotkey_section(ui);
                            self.render_audio_notify_section(ui);
                        });
                }
                ActiveTab::Clips => {
                    self.render_clips_tab(ui, ctx);
                }
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.player.close();
    }
}
