#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::{anyhow, Context, Result};
use crossbeam_channel::Receiver;
use kripp::audio::{self, AudioPipelineHandle};
use kripp::buffer::ReplayBuffer;
use kripp::config::{Config, HotkeyConfig};
use kripp::ipc;
use kripp::muxer;
use kripp::notify;
use kripp::tray;
use kripp::types::{AppCommand, MediaClock, PacketSink, TICKS_PER_SEC};
use kripp::video::{self, VideoPipelineHandle};
use log::{error, info, warn};
use parking_lot::Mutex;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

struct CliArgs {
    config_path: Option<PathBuf>,
    output_dir_override: Option<PathBuf>,
    self_test_secs: Option<u64>,
    no_chime: bool,
    print_default_config: bool,
    show_help: bool,
}

fn attach_parent_console_if_needed() {
    unsafe {
        // Preserve already-redirected stdout handles (pipes/files); otherwise attach to
        // a parent terminal (PowerShell/cmd) if launched from a shell, without ever spawning
        // a console window when double-clicked from Explorer.
        let has_stdout = GetStdHandle(STD_OUTPUT_HANDLE)
            .map(|h| !h.is_invalid() && !h.0.is_null())
            .unwrap_or(false);
        if !has_stdout {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn parse_cli_args() -> Result<CliArgs> {
    let mut args = CliArgs {
        config_path: None,
        output_dir_override: None,
        self_test_secs: None,
        no_chime: false,
        print_default_config: false,
        show_help: false,
    };

    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => args.show_help = true,
            "--no-chime" => args.no_chime = true,
            "--print-default-config" => args.print_default_config = true,
            "--config" => {
                let val = iter
                    .next()
                    .ok_or_else(|| anyhow!("--config requires a path argument"))?;
                args.config_path = Some(PathBuf::from(val));
            }
            "--output-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| anyhow!("--output-dir requires a directory path"))?;
                args.output_dir_override = Some(PathBuf::from(val));
            }
            "--self-test" => {
                let val = iter
                    .next()
                    .ok_or_else(|| anyhow!("--self-test requires a duration in seconds"))?;
                let secs: u64 = val
                    .parse()
                    .with_context(|| format!("invalid --self-test seconds value: {val}"))?;
                anyhow::ensure!(secs >= 2, "--self-test duration must be at least 2 seconds");
                args.self_test_secs = Some(secs);
            }
            other => {
                return Err(anyhow!(
                    "unknown argument: {other} (use --help for usage)"
                ));
            }
        }
    }

    Ok(args)
}

fn print_help() {
    println!(
        "KRIPP v{} - Ultra-lightweight Windows replay buffer clipper\n\
         \n\
         USAGE:\n\
           kripp.exe [OPTIONS]\n\
         \n\
         OPTIONS:\n\
           --config <PATH>          Path to kripp.toml configuration file\n\
           --output-dir <DIR>       Override clip output directory (default: D:\\Clips)\n\
           --self-test <SECS>       Run non-interactive capture -> save MP4 -> benchmark test\n\
           --no-chime               Disable save confirmation chime sound\n\
           --print-default-config   Print the default kripp.toml to stdout and exit\n\
           -h, --help               Show this help message",
        env!("CARGO_PKG_VERSION")
    );
}

fn init_logging() {
    let env = env_logger::Env::default().default_filter_or("info");
    env_logger::Builder::from_env(env)
        .format_timestamp_millis()
        .init();
}

#[derive(Debug, Clone, Copy)]
struct ProcessMemInfo {
    working_set_bytes: usize,
    private_bytes: usize,
}

fn query_process_memory() -> Option<ProcessMemInfo> {
    let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
    pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            pmc.cb,
        )
    };
    if ok.is_ok() {
        Some(ProcessMemInfo {
            working_set_bytes: pmc.WorkingSetSize,
            private_bytes: pmc.PrivateUsage,
        })
    } else {
        None
    }
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn query_process_cpu_100ns() -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok.is_ok() {
        Some(filetime_to_u64(kernel).saturating_add(filetime_to_u64(user)))
    } else {
        None
    }
}

fn save_clip_now(buffer: &ReplayBuffer, config: &Config, play_sound: bool) -> Result<PathBuf> {
    let t0 = Instant::now();
    let snapshot = buffer.snapshot().context("failed to snapshot replay buffer")?;
    let snap_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let video_frames = snapshot.video_packets.len();
    let audio_frames: usize = snapshot.audio_tracks.iter().map(|t| t.packets.len()).sum();
    let clip_secs = snapshot
        .video_packets
        .last()
        .map(|p| (p.pts_100ns + p.duration_100ns) as f64 / TICKS_PER_SEC as f64)
        .unwrap_or(0.0);

    let out_path = muxer::write_mp4(
        &snapshot,
        &config.output.dir,
        &config.output.filename_prefix,
    )
    .context("failed to mux replay clip to MP4")?;

    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let file_size = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);

    info!(
        "Saved clip: {} ({:.2} MB, {:.2}s, {} video frames, {} audio frames, snapshot={:.1}ms, total={:.1}ms)",
        out_path.display(),
        file_size as f64 / (1024.0 * 1024.0),
        clip_secs,
        video_frames,
        audio_frames,
        snap_ms,
        total_ms
    );

    if play_sound && config.notify.chime {
        notify::play_save_chime(config.notify.chime_volume);
    }

    Ok(out_path)
}

fn start_pipelines(
    config: &Config,
    buffer: Arc<ReplayBuffer>,
    clock: MediaClock,
    running: Arc<AtomicBool>,
) -> Result<(VideoPipelineHandle, Option<AudioPipelineHandle>)> {
    let sink: Arc<dyn PacketSink> = buffer;

    let video_handle = video::spawn_video_pipeline(
        config.video.clone(),
        Arc::clone(&sink),
        clock.clone(),
        Arc::clone(&running),
    )
    .context("failed to start video capture/encoding pipeline")?;

    info!(
        "Video pipeline active: capture='{}', encoder='{}', hardware={}, zero_copy_d3d11={}, {}x{}@{}fps, {:.1} Mbps, GOP={}s",
        video_handle.capture_backend(),
        video_handle.encoder_name(),
        video_handle.is_hardware(),
        video_handle.uses_zero_copy_d3d11(),
        config.video.width,
        config.video.height,
        config.video.fps,
        config.video.bitrate_bps as f64 / 1_000_000.0,
        config.video.gop_secs,
    );

    let audio_handle = match audio::spawn_audio_pipelines(
        config.audio.clone(),
        sink,
        clock,
        Arc::clone(&running),
    ) {
        Ok(h) => {
            info!(
                "Audio pipeline active: {} track(s) ({})",
                h.track_count(),
                h.active_tracks()
                    .iter()
                    .map(|t| format!(
                        "#{} '{}' {}Hz {}ch",
                        t.track_id, t.name, t.sample_rate, t.channels
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            Some(h)
        }
        Err(err) => {
            warn!("Audio pipeline failed to initialize (continuing video-only): {err:#}");
            None
        }
    };

    Ok((video_handle, audio_handle))
}

/// Active capture + buffer runtime owned by the controller thread so `AppCommand::ReloadConfig`
/// can hot-swap pipelines cleanly with zero locks on the capture path.
struct LiveRuntime {
    config: Config,
    buffer: Arc<ReplayBuffer>,
    pipeline_running: Arc<AtomicBool>,
    video_handle: VideoPipelineHandle,
    audio_handle: Option<AudioPipelineHandle>,
}

impl LiveRuntime {
    fn start(config: Config) -> Result<Self> {
        let pipeline_running = Arc::new(AtomicBool::new(true));
        let clock = MediaClock::new();
        let buffer = Arc::new(ReplayBuffer::new(
            config.buffer.duration_secs,
            config.buffer.keyframe_margin_secs,
        ));
        let (video_handle, audio_handle) = start_pipelines(
            &config,
            Arc::clone(&buffer),
            clock,
            Arc::clone(&pipeline_running),
        )?;
        Ok(Self {
            config,
            buffer,
            pipeline_running,
            video_handle,
            audio_handle,
        })
    }

    fn stop(self) {
        self.pipeline_running.store(false, Ordering::SeqCst);
        if let Err(err) = self.video_handle.join() {
            warn!("Video pipeline exited with error: {err:#}");
        }
        if let Some(ah) = self.audio_handle {
            ah.join();
        }
    }
}

fn reload_runtime(
    current: LiveRuntime,
    config_path: &Path,
    output_dir_override: Option<&Path>,
    no_chime: bool,
    shared_hotkey: &Arc<Mutex<HotkeyConfig>>,
) -> LiveRuntime {
    let t0 = Instant::now();
    let mut new_cfg = match Config::load_from_path(config_path, false) {
        Ok(c) => c,
        Err(err) => {
            error!(
                "Hot-reload rejected invalid config {} (keeping current config): {err:#}",
                config_path.display()
            );
            if current.config.notify.chime {
                notify::play_error_tone(current.config.notify.chime_volume);
            }
            return current;
        }
    };

    if let Some(dir) = output_dir_override {
        new_cfg.output.dir = dir.to_path_buf();
    }
    if no_chime {
        new_cfg.notify.chime = false;
    }

    let hotkey_changed = new_cfg.hotkey != current.config.hotkey;
    let pipeline_changed = new_cfg.video != current.config.video
        || new_cfg.audio != current.config.audio
        || new_cfg.buffer != current.config.buffer;

    if hotkey_changed {
        *shared_hotkey.lock() = new_cfg.hotkey.clone();
        let posted = tray::notify_hotkey_reload();
        info!(
            "Requested live hotkey update -> '{}' (posted={})",
            new_cfg.hotkey.display_string(),
            posted
        );
    }

    if !pipeline_changed {
        let mut updated = current;
        updated.config = new_cfg;
        info!(
            "Hot-reloaded non-pipeline config in {:.1}ms (replay buffer preserved)",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        return updated;
    }

    let prev_cfg = current.config.clone();
    info!("Hot-reloading KRIPP pipelines with updated config...");
    current.stop();

    match LiveRuntime::start(new_cfg) {
        Ok(reloaded) => {
            info!(
                "Hot-reloaded KRIPP pipelines cleanly in {:.1}ms",
                t0.elapsed().as_secs_f64() * 1000.0
            );
            reloaded
        }
        Err(err) => {
            error!(
                "Failed to restart pipelines with updated config ({err:#}); rolling back to previous config"
            );
            if prev_cfg.notify.chime {
                notify::play_error_tone(prev_cfg.notify.chime_volume);
            }
            if hotkey_changed {
                *shared_hotkey.lock() = prev_cfg.hotkey.clone();
                let _ = tray::notify_hotkey_reload();
            }
            LiveRuntime::start(prev_cfg).expect("failed to roll back KRIPP pipelines to previous working config")
        }
    }
}

fn run_command_worker(
    cmd_rx: Receiver<AppCommand>,
    mut runtime: LiveRuntime,
    config_path: PathBuf,
    output_dir_override: Option<PathBuf>,
    no_chime: bool,
    shared_hotkey: Arc<Mutex<HotkeyConfig>>,
    app_running: Arc<AtomicBool>,
) {
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            AppCommand::SaveClip => {
                if let Err(err) = save_clip_now(&runtime.buffer, &runtime.config, true) {
                    error!("Failed to save replay clip: {err:#}");
                    if runtime.config.notify.chime {
                        notify::play_error_tone(runtime.config.notify.chime_volume);
                    }
                }
            }
            AppCommand::OpenClipsFolder => {
                if let Err(err) = tray::open_folder_in_explorer(&runtime.config.output.dir) {
                    error!(
                        "Failed to open clips folder {}: {err:#}",
                        runtime.config.output.dir.display()
                    );
                }
            }
            AppCommand::OpenKropp => {
                if !ipc::focus_window_by_title(ipc::KROPP_WINDOW_TITLE) {
                    if let Err(err) = ipc::launch_sibling_exe("kropp.exe") {
                        error!("Failed to launch KROPP: {err:#}");
                        if runtime.config.notify.chime {
                            notify::play_error_tone(runtime.config.notify.chime_volume);
                        }
                    }
                }
            }
            AppCommand::ReloadConfig => {
                runtime = reload_runtime(
                    runtime,
                    &config_path,
                    output_dir_override.as_deref(),
                    no_chime,
                    &shared_hotkey,
                );
            }
            AppCommand::Quit => {
                info!("Quit command received; shutting down KRIPP");
                app_running.store(false, Ordering::SeqCst);
                break;
            }
        }
    }

    runtime.stop();
}

fn run_self_test(config: Config, duration_secs: u64) -> Result<()> {
    info!(
        "Starting KRIPP self-test: capture_secs={}, output_dir={}, buffer_secs={}",
        duration_secs,
        config.output.dir.display(),
        config.buffer.duration_secs
    );

    let running = Arc::new(AtomicBool::new(true));
    let clock = MediaClock::new();
    let buffer = Arc::new(ReplayBuffer::new(
        config.buffer.duration_secs,
        config.buffer.keyframe_margin_secs,
    ));

    let (video_handle, audio_handle) =
        start_pipelines(&config, Arc::clone(&buffer), clock, Arc::clone(&running))?;

    let logical_cpus = thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0);

    // Let pipelines warm up briefly before measuring steady-state CPU/RAM.
    thread::sleep(Duration::from_millis(500));

    let bench_wall_start = Instant::now();
    let bench_cpu_start = query_process_cpu_100ns().unwrap_or(0);

    let mut ws_samples_mb = Vec::new();
    let mut priv_samples_mb = Vec::new();
    let mut peak_ws_mb: f64 = 0.0;
    let mut peak_priv_mb: f64 = 0.0;

    let capture_start = Instant::now();
    let target_dur = Duration::from_secs(duration_secs);
    let mut next_tick = Duration::from_secs(1);

    while capture_start.elapsed() < target_dur {
        let remaining = target_dur.saturating_sub(capture_start.elapsed());
        let step = remaining.min(Duration::from_millis(250));
        thread::sleep(step);

        if capture_start.elapsed() >= next_tick || capture_start.elapsed() >= target_dur {
            next_tick += Duration::from_secs(1);
            let stats = buffer.stats();
            if let Some(mem) = query_process_memory() {
                let ws_mb = mem.working_set_bytes as f64 / (1024.0 * 1024.0);
                let priv_mb = mem.private_bytes as f64 / (1024.0 * 1024.0);
                ws_samples_mb.push(ws_mb);
                priv_samples_mb.push(priv_mb);
                peak_ws_mb = peak_ws_mb.max(ws_mb);
                peak_priv_mb = peak_priv_mb.max(priv_mb);
                info!(
                    "t={:.1}s | RAM WS={:.1} MB Priv={:.1} MB | buf={:.2}s video={}pkts ({:.2} MB) audio={}pkts ({:.2} MB)",
                    capture_start.elapsed().as_secs_f64(),
                    ws_mb,
                    priv_mb,
                    stats.buffered_duration_secs,
                    stats.buffered_video_packets,
                    stats.buffered_video_bytes as f64 / (1024.0 * 1024.0),
                    stats.buffered_audio_packets,
                    stats.buffered_audio_bytes as f64 / (1024.0 * 1024.0),
                );
            }
        }
    }

    let bench_wall_100ns = bench_wall_start.elapsed().as_secs_f64() * TICKS_PER_SEC as f64;
    let bench_cpu_end = query_process_cpu_100ns().unwrap_or(bench_cpu_start);
    let cpu_delta_100ns = bench_cpu_end.saturating_sub(bench_cpu_start) as f64;
    let single_core_cpu_pct = if bench_wall_100ns > 0.0 {
        (cpu_delta_100ns / bench_wall_100ns) * 100.0
    } else {
        0.0
    };
    let total_cpu_pct = single_core_cpu_pct / logical_cpus;

    // Trigger clip save while pipelines are live (matching real hotkey save behavior).
    let out_path = save_clip_now(&buffer, &config, config.notify.chime)?;
    let out_bytes = std::fs::metadata(&out_path)
        .with_context(|| format!("saved MP4 missing at {}", out_path.display()))?
        .len();

    // Sample memory right after save as well.
    if let Some(mem) = query_process_memory() {
        let ws_mb = mem.working_set_bytes as f64 / (1024.0 * 1024.0);
        let priv_mb = mem.private_bytes as f64 / (1024.0 * 1024.0);
        peak_ws_mb = peak_ws_mb.max(ws_mb);
        peak_priv_mb = peak_priv_mb.max(priv_mb);
    }

    let final_stats = buffer.stats();
    let capture_backend = video_handle.capture_backend().to_string();
    let encoder_name = video_handle.encoder_name().to_string();
    let is_hardware = video_handle.is_hardware();
    let uses_zero_copy = video_handle.uses_zero_copy_d3d11();
    let audio_track_count = audio_handle.as_ref().map(|h| h.track_count()).unwrap_or(0);

    // Cleanly stop and join all capture threads.
    running.store(false, Ordering::SeqCst);
    video_handle
        .join()
        .context("video pipeline thread returned error during shutdown")?;
    if let Some(ah) = audio_handle {
        ah.join();
    }

    let avg_ws_mb = if ws_samples_mb.is_empty() {
        peak_ws_mb
    } else {
        ws_samples_mb.iter().sum::<f64>() / ws_samples_mb.len() as f64
    };
    let avg_priv_mb = if priv_samples_mb.is_empty() {
        peak_priv_mb
    } else {
        priv_samples_mb.iter().sum::<f64>() / priv_samples_mb.len() as f64
    };

    println!("\n=== KRIPP SELF-TEST SUMMARY ===");
    println!("Capture backend:    {}", capture_backend);
    println!("Encoder:            {} (hardware={}, zero_copy_d3d11={})", encoder_name, is_hardware, uses_zero_copy);
    println!("Audio tracks:       {}", audio_track_count);
    println!("Buffer telemetry:   {:.2}s ({} video pkts / {:.2} MB, {} audio pkts / {:.2} MB)",
        final_stats.buffered_duration_secs,
        final_stats.buffered_video_packets,
        final_stats.buffered_video_bytes as f64 / (1024.0 * 1024.0),
        final_stats.buffered_audio_packets,
        final_stats.buffered_audio_bytes as f64 / (1024.0 * 1024.0),
    );
    println!("Saved MP4:          {} ({} bytes / {:.2} MB)", out_path.display(), out_bytes, out_bytes as f64 / (1024.0 * 1024.0));
    println!("WorkingSet RAM:     avg={:.1} MB, peak={:.1} MB", avg_ws_mb, peak_ws_mb);
    println!("Private RAM:        avg={:.1} MB, peak={:.1} MB", avg_priv_mb, peak_priv_mb);
    println!("Process CPU:        total={:.2}% (single-core={:.2}%, logical_cpus={})", total_cpu_pct, single_core_cpu_pct, logical_cpus as usize);
    println!("Status:             PASS");

    Ok(())
}

fn run_interactive(
    config: Config,
    config_path: PathBuf,
    output_dir_override: Option<PathBuf>,
    no_chime: bool,
) -> Result<()> {
    if ipc::is_kripp_running() {
        warn!("Another KRIPP instance is already running; exiting cleanly");
        return Ok(());
    }

    info!(
        "Starting KRIPP v{} (config={}, hotkey={}, output={})",
        env!("CARGO_PKG_VERSION"),
        config_path.display(),
        config.hotkey.display_string(),
        config.output.dir.display()
    );

    let app_running = Arc::new(AtomicBool::new(true));
    let shared_hotkey = Arc::new(Mutex::new(config.hotkey.clone()));
    let runtime = LiveRuntime::start(config)?;

    let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<AppCommand>(16);
    let worker_running = Arc::clone(&app_running);
    let worker_hotkey = Arc::clone(&shared_hotkey);
    let controller_thread = thread::Builder::new()
        .name("kripp-controller".to_string())
        .spawn(move || {
            run_command_worker(
                cmd_rx,
                runtime,
                config_path,
                output_dir_override,
                no_chime,
                worker_hotkey,
                worker_running,
            )
        })
        .context("failed to spawn kripp-controller thread")?;

    // Main thread hosts global hotkey (WM_HOTKEY), Win32 IPC (KRIPP_IPC_WINDOW), and tray icon/menu.
    let tray_res = tray::run_tray_loop_shared(shared_hotkey, cmd_tx, Arc::clone(&app_running));

    // Signal shutdown and wait for controller thread to finish any in-flight save and stop pipelines.
    app_running.store(false, Ordering::SeqCst);
    let _ = controller_thread.join();

    tray_res.context("tray/hotkey loop failed")?;
    info!("KRIPP exited cleanly");
    Ok(())
}

fn main() -> Result<()> {
    attach_parent_console_if_needed();

    let args = parse_cli_args()?;

    if args.show_help {
        print_help();
        return Ok(());
    }

    if args.print_default_config {
        println!("{}", Config::default().to_toml_pretty()?);
        return Ok(());
    }

    init_logging();

    let (mut config, config_path) = if let Some(path) = args.config_path {
        let cfg = Config::load_from_path(&path, false)?;
        (cfg, path)
    } else if args.self_test_secs.is_some() {
        let default_path = ipc::default_config_path();
        let cfg = if default_path.exists() {
            Config::load_from_path(&default_path, false)?
        } else {
            Config::default()
        };
        (cfg, default_path)
    } else {
        let default_path = ipc::default_config_path();
        let cfg = Config::load_or_create_default(&default_path)?;
        (cfg, default_path)
    };

    if let Some(ref dir) = args.output_dir_override {
        config.output.dir = dir.clone();
    }
    if args.no_chime {
        config.notify.chime = false;
    }

    if let Some(secs) = args.self_test_secs {
        run_self_test(config, secs)
    } else {
        run_interactive(config, config_path, args.output_dir_override, args.no_chime)
    }
}
