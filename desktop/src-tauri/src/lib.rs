mod auth;
mod deps;

use auth::{AuthInfo, AuthState};
use deps::{
    cleanup_path, ensure_toolchain, new_work_dir, silent_command, tools_ready, user_facing_error,
    yt_dlp_common_args, Toolchain,
};
use serde::Serialize;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tauri::{AppHandle, Emitter, State};

struct AppAuth(Mutex<AuthState>);

struct DownloadCtl {
    child: Mutex<Option<Child>>,
    cancel: AtomicBool,
    work_dir: Mutex<Option<PathBuf>>,
}

#[derive(Serialize)]
struct DownloadResult {
    path: String,
    message: String,
}

#[derive(Serialize)]
struct ToolsStatus {
    ready: bool,
    message: String,
}

#[derive(Clone, Serialize)]
struct ProgressEvent {
    phase: String,
    percent: Option<f64>,
    detail: String,
}

fn emit_progress(app: &AppHandle, phase: &str, percent: Option<f64>, detail: &str) {
    let _ = app.emit(
        "download-progress",
        ProgressEvent {
            phase: phase.to_string(),
            percent,
            detail: detail.to_string(),
        },
    );
}

/// True for leftover stream files like `title [id].f396.mp4` (video-only / incomplete).
fn is_format_id_fragment(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !matches!(ext, "mp4" | "webm" | "m4a" | "mkv" | "opus") {
        return false;
    }
    let Some((_, fmt)) = stem.rsplit_once('.') else {
        return false;
    };
    fmt.starts_with('f') && fmt.len() > 1 && fmt[1..].chars().all(|c| c.is_ascii_digit())
}

fn parse_progress_line(app: &AppHandle, line: &str) {
    let lower = line.to_lowercase();
    if lower.contains("[merger]") || lower.contains("merging formats") {
        emit_progress(app, "merging", Some(92.0), "Joining picture and sound…");
        return;
    }
    if lower.contains("[extractaudio]") || lower.contains("[ffmpeg]") {
        emit_progress(app, "merging", Some(95.0), "Converting audio…");
        return;
    }
    if lower.contains("[download]") {
        if let Some(pct) = line
            .split_whitespace()
            .find_map(|t| t.strip_suffix('%').and_then(|n| n.parse::<f64>().ok()))
        {
            let clamped = pct.clamp(0.0, 100.0);
            emit_progress(
                app,
                "downloading",
                Some(clamped * 0.9), // leave headroom for merge
                &format!("Downloading… {clamped:.0}%"),
            );
            return;
        }
        if lower.contains("destination:") {
            emit_progress(app, "downloading", None, "Downloading…");
        }
    }
}

fn default_downloads_dir() -> Result<PathBuf, String> {
    dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
        .ok_or_else(|| "Could not resolve Downloads folder".to_string())
}

fn video_format(quality: &str) -> String {
    match quality {
        "360" => "bv*[height<=360]+ba/b[height<=360]/b".into(),
        "480" => "bv*[height<=480]+ba/b[height<=480]/b".into(),
        "1080" => "bv*[height<=1080]+ba/b[height<=1080]/b".into(),
        "best" => "bv*+ba/b".into(),
        _ => "bv*[height<=720]+ba/b[height<=720]/b".into(),
    }
}

fn audio_quality_arg(quality: &str) -> &'static str {
    match quality {
        "128" => "5",
        "256" => "2",
        "320" => "0",
        _ => "3",
    }
}

fn audio_bitrate_kbps(quality: &str) -> u64 {
    match quality {
        "128" => 128,
        "256" => 256,
        "320" => 320,
        _ => 192,
    }
}

fn format_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let v = n as f64;
    if v >= GB {
        format!("{:.2} GB", v / GB)
    } else if v >= MB {
        format!("{:.1} MB", v / MB)
    } else if v >= KB {
        format!("{:.0} KB", v / KB)
    } else {
        format!("{n} B")
    }
}

fn format_size_field(fmt: &serde_json::Value, duration: Option<f64>) -> (Option<u64>, bool) {
    if let Some(n) = fmt.get("filesize").and_then(|v| v.as_u64()).filter(|n| *n > 0) {
        return (Some(n), false);
    }
    if let Some(n) = fmt
        .get("filesize_approx")
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
    {
        return (Some(n), true);
    }
    let tbr = fmt
        .get("tbr")
        .and_then(|v| v.as_f64())
        .or_else(|| fmt.get("abr").and_then(|v| v.as_f64()))
        .or_else(|| fmt.get("vbr").and_then(|v| v.as_f64()))
        .filter(|b| *b > 0.0);
    let dur = duration
        .or_else(|| fmt.get("duration").and_then(|v| v.as_f64()))
        .filter(|d| *d > 0.0);
    match (tbr, dur) {
        (Some(tbr), Some(dur)) => (Some((dur * tbr * 125.0).round() as u64), true),
        _ => (None, true),
    }
}

fn size_from_selected(info: &serde_json::Value, duration: Option<f64>) -> Result<SizeEstimate, String> {
    let mut total = 0u64;
    let mut approx = false;
    let mut any = false;

    if let Some(parts) = info.get("requested_formats").and_then(|v| v.as_array()) {
        for part in parts {
            if let (Some(n), was_approx) = format_size_field(part, duration) {
                total += n;
                any = true;
                approx |= was_approx;
            }
        }
    } else if let (Some(n), was_approx) = format_size_field(info, duration) {
        total = n;
        any = true;
        approx = was_approx;
    }

    if !any || total == 0 {
        let tbr = info
            .get("tbr")
            .and_then(|v| v.as_f64())
            .filter(|b| *b > 0.0)
            .or_else(|| {
                info.get("requested_formats")
                    .and_then(|v| v.as_array())
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p.get("tbr").and_then(|v| v.as_f64()))
                            .sum::<f64>()
                    })
                    .filter(|b| *b > 0.0)
            });
        if let (Some(dur), Some(tbr)) = (duration.filter(|d| *d > 0.0), tbr) {
            total = (dur * tbr * 125.0).round() as u64;
            any = total > 0;
            approx = true;
        }
    }

    if !any || total == 0 {
        return Err("Size not available for this quality.".into());
    }

    let label = if approx {
        format!("~{}", format_bytes(total))
    } else {
        format_bytes(total)
    };
    Ok(SizeEstimate {
        bytes: total,
        label,
        approximate: approx,
    })
}

#[derive(Serialize)]
struct SizeEstimate {
    bytes: u64,
    label: String,
    approximate: bool,
}

fn read_pipe(child: &mut Child) -> (String, String) {
    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    (stdout, stderr)
}

fn clear_work(ctl: &DownloadCtl) {
    if let Ok(mut guard) = ctl.work_dir.lock() {
        if let Some(dir) = guard.take() {
            cleanup_path(&dir);
        }
    }
}

fn unique_dest(dir: &Path, file_name: &str) -> PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for i in 2..1000 {
        let p = dir.join(format!("{stem} ({i}){ext}"));
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{stem}-{}{ext}", rand::random::<u32>()))
}

fn promote_to_save_dir(produced: &Path, save_dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(save_dir).map_err(|e| e.to_string())?;
    let name = produced
        .file_name()
        .ok_or_else(|| "Missing output file name".to_string())?;
    let dest = unique_dest(save_dir, &name.to_string_lossy());
    if fs::rename(produced, &dest).is_err() {
        fs::copy(produced, &dest).map_err(|e| format!("Could not save file: {e}"))?;
        let _ = fs::remove_file(produced);
    }
    Ok(dest)
}

fn run_yt_dlp_json(tools: &Toolchain, extra: &[String]) -> Result<serde_json::Value, String> {
    let mut args = yt_dlp_common_args(tools);
    args.extend([
        "--skip-download".into(),
        "--no-warnings".into(),
        "-J".into(),
    ]);
    args.extend(extra.iter().cloned());

    let output = silent_command(&tools.yt_dlp)
        .args(&args)
        .output()
        .map_err(|e| format!("Could not read video info: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(user_facing_error(&err));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("Could not read video info: {e}"))
}

#[tauri::command]
fn ensure_download_tools() -> Result<ToolsStatus, String> {
    if tools_ready() {
        return Ok(ToolsStatus {
            ready: true,
            message: "Ready.".into(),
        });
    }
    ensure_toolchain()?;
    Ok(ToolsStatus {
        ready: true,
        message: "Download tools ready.".into(),
    })
}

#[tauri::command]
fn estimate_download_size(
    url: String,
    audio_only: bool,
    quality: String,
) -> Result<SizeEstimate, String> {
    let url = url.trim().to_string();
    let quality = quality.trim().to_string();
    if url.is_empty() {
        return Err("Paste a YouTube URL.".into());
    }
    if !url.contains("youtube.com") && !url.contains("youtu.be") {
        return Err("URL must be a YouTube link.".into());
    }

    let tools = ensure_toolchain()?;
    let mut extra = Vec::new();
    if audio_only {
        extra.push(url.clone());
    } else {
        extra.extend(["-f".into(), video_format(&quality), url.clone()]);
    }
    let info = run_yt_dlp_json(&tools, &extra)?;
    let duration = info.get("duration").and_then(|v| v.as_f64());

    if audio_only {
        let dur = duration.ok_or_else(|| "Could not read video duration.".to_string())?;
        let kbps = audio_bitrate_kbps(&quality);
        let bytes = (dur * kbps as f64 * 125.0).round() as u64;
        return Ok(SizeEstimate {
            bytes,
            label: format!("~{}", format_bytes(bytes)),
            approximate: true,
        });
    }

    size_from_selected(&info, duration)
}

#[tauri::command]
fn get_auth(auth: State<'_, AppAuth>) -> Result<AuthInfo, String> {
    auth::ensure_access_token(&auth.0)
}

#[tauri::command]
fn restore_session(auth: State<'_, AppAuth>) -> Result<AuthInfo, String> {
    auth::restore_session(&auth.0)
}

#[tauri::command]
fn sign_in(auth: State<'_, AppAuth>) -> Result<AuthInfo, String> {
    auth::sign_in(&auth.0)
}

#[tauri::command]
fn sign_out(auth: State<'_, AppAuth>) -> Result<AuthInfo, String> {
    let mut g = auth.0.lock().map_err(|_| "Auth lock poisoned".to_string())?;
    auth::sign_out(&mut g);
    Ok(auth::auth_status(&g))
}

#[tauri::command]
fn cancel_download(ctl: State<'_, DownloadCtl>) -> Result<(), String> {
    ctl.cancel.store(true, Ordering::SeqCst);
    if let Ok(mut guard) = ctl.child.lock() {
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
    }
    Ok(())
}

#[tauri::command]
fn download_youtube(
    app: AppHandle,
    url: String,
    audio_only: bool,
    quality: String,
    save_dir: Option<String>,
    ctl: State<'_, DownloadCtl>,
) -> Result<DownloadResult, String> {
    let url = url.trim().to_string();
    if url.is_empty() {
        return Err("Paste a YouTube URL.".into());
    }
    if !url.contains("youtube.com") && !url.contains("youtu.be") {
        return Err("URL must be a YouTube link.".into());
    }

    ctl.cancel.store(false, Ordering::SeqCst);
    clear_work(&ctl);

    emit_progress(&app, "preparing", Some(2.0), "Preparing download tools…");
    let tools = ensure_toolchain().map_err(|e| {
        emit_progress(&app, "error", None, &e);
        e
    })?;

    let save_dir = match save_dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => default_downloads_dir()?,
    };
    fs::create_dir_all(&save_dir).map_err(|e| e.to_string())?;

    let work = new_work_dir()?;
    {
        let mut guard = ctl
            .work_dir
            .lock()
            .map_err(|_| "Download lock poisoned".to_string())?;
        *guard = Some(work.clone());
    }

    let template = work
        .join("%(title).80B [%(id)s].%(ext)s")
        .to_string_lossy()
        .to_string();

    let mut args = yt_dlp_common_args(&tools);
    args.extend([
        "-o".into(),
        template,
        "--print".into(),
        "after_move:filepath".into(),
        "--progress".into(),
    ]);

    if audio_only {
        args.extend([
            "-x".into(),
            "--audio-format".into(),
            "mp3".into(),
            "--audio-quality".into(),
            audio_quality_arg(quality.trim()).into(),
        ]);
    } else {
        args.extend([
            "-f".into(),
            video_format(quality.trim()),
            "--merge-output-format".into(),
            "mp4".into(),
        ]);
    }
    args.push(url);

    emit_progress(&app, "downloading", Some(5.0), "Starting download…");

    let mut child = silent_command(&tools.yt_dlp)
        .args(&args)
        .spawn()
        .map_err(|e| {
            clear_work(&ctl);
            format!("Could not start download: {e}")
        })?;

    let stderr_acc = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        let app_progress = app.clone();
        let acc = stderr_acc.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().flatten() {
                if let Ok(mut buf) = acc.lock() {
                    buf.push_str(&line);
                    buf.push('\n');
                }
                parse_progress_line(&app_progress, &line);
            }
        });
    }

    {
        let mut guard = ctl
            .child
            .lock()
            .map_err(|_| "Download lock poisoned".to_string())?;
        *guard = Some(child);
    }

    loop {
        if ctl.cancel.load(Ordering::SeqCst) {
            if let Ok(mut guard) = ctl.child.lock() {
                if let Some(c) = guard.as_mut() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                *guard = None;
            }
            clear_work(&ctl);
            emit_progress(&app, "error", None, "Download cancelled.");
            return Err("Download cancelled.".into());
        }

        {
            let mut guard = ctl
                .child
                .lock()
                .map_err(|_| "Download lock poisoned".to_string())?;
            let child = guard
                .as_mut()
                .ok_or_else(|| "Download process missing.".to_string())?;
            match child.try_wait() {
                Ok(Some(status)) => {
                    let (stdout, _) = read_pipe(child);
                    let _ = guard.take();
                    let stderr = stderr_acc
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    if ctl.cancel.load(Ordering::SeqCst) {
                        clear_work(&ctl);
                        emit_progress(&app, "error", None, "Download cancelled.");
                        return Err("Download cancelled.".into());
                    }
                    if !status.success() {
                        clear_work(&ctl);
                        let msg = user_facing_error(&stderr);
                        emit_progress(&app, "error", None, &msg);
                        return Err(msg);
                    }
                    let produced = stdout
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .last()
                        .map(PathBuf::from);
                    let Some(produced) = produced.filter(|p| p.is_file()) else {
                        clear_work(&ctl);
                        let msg = "Download finished but no file was produced.".to_string();
                        emit_progress(&app, "error", None, &msg);
                        return Err(msg);
                    };
                    if is_format_id_fragment(&produced) {
                        clear_work(&ctl);
                        let msg = "Download incomplete (picture and sound were not joined). Please try again.".to_string();
                        emit_progress(&app, "error", None, &msg);
                        return Err(msg);
                    }
                    emit_progress(&app, "saving", Some(98.0), "Saving file…");
                    let final_path = promote_to_save_dir(&produced, &save_dir)?;
                    clear_work(&ctl);
                    emit_progress(
                        &app,
                        "done",
                        Some(100.0),
                        if audio_only { "MP3 ready." } else { "MP4 ready." },
                    );
                    return Ok(DownloadResult {
                        message: if audio_only {
                            "MP3 saved.".into()
                        } else {
                            "MP4 saved.".into()
                        },
                        path: final_path.to_string_lossy().to_string(),
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = guard.take();
                    clear_work(&ctl);
                    let msg = format!("Download failed: {e}");
                    emit_progress(&app, "error", None, &msg);
                    return Err(msg);
                }
            }
        }

        thread::sleep(Duration::from_millis(200));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppAuth(Mutex::new(AuthState::default())))
        .manage(DownloadCtl {
            child: Mutex::new(None),
            cancel: AtomicBool::new(false),
            work_dir: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            download_youtube,
            cancel_download,
            estimate_download_size,
            ensure_download_tools,
            get_auth,
            restore_session,
            sign_in,
            sign_out
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
