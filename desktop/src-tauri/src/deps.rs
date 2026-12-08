//! Download tooling the app owns: yt-dlp, ffmpeg/ffprobe, Deno (YouTube JS).
//! Prefer app-managed binaries under the local data dir; never flash a console.

use std::fs::{self, File};
use std::io::copy;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use zip::ZipArchive;

pub struct Toolchain {
    pub yt_dlp: PathBuf,
    pub ffmpeg_dir: PathBuf,
    pub deno: PathBuf,
}

pub fn app_data_dir() -> Result<PathBuf, String> {
    let base = dirs::data_local_dir()
        .ok_or_else(|| "No local data directory".to_string())?
        .join("ytube-download");
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    Ok(base)
}

pub fn bin_dir() -> Result<PathBuf, String> {
    let dir = app_data_dir()?.join("bin");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

pub fn work_root() -> Result<PathBuf, String> {
    let dir = app_data_dir()?.join("work");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// New empty work folder for one download; caller must clean up.
pub fn new_work_dir() -> Result<PathBuf, String> {
    let name = format!(
        "job-{}-{}",
        std::process::id(),
        &format!("{:08x}", rand::random::<u32>())
    );
    let dir = work_root()?.join(name);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

pub fn cleanup_path(path: &Path) {
    if path.exists() {
        let _ = fs::remove_dir_all(path);
        let _ = fs::remove_file(path);
    }
}

fn exe(name: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn set_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).map_err(|e| e.to_string())?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).map_err(|e| e.to_string())?;
    }
    let _ = path;
    Ok(())
}

/// Spawn helper: no console window on Windows; pipes only.
pub fn silent_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .user_agent("YouTube-Download/AI-forAll")
        .build()
        .map_err(|e| e.to_string())?;
    let bytes = client
        .get(url)
        .send()
        .map_err(|e| format!("Download failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Download failed: {e}"))?
        .bytes()
        .map_err(|e| e.to_string())?;
    Ok(bytes.to_vec())
}

fn extract_zip_files(zip_bytes: &[u8], dest_dir: &Path, want: &[&str]) -> Result<(), String> {
    fs::create_dir_all(dest_dir).map_err(|e| e.to_string())?;
    let cursor = std::io::Cursor::new(zip_bytes);
    let mut archive = ZipArchive::new(cursor).map_err(|e| format!("Bad zip: {e}"))?;

    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("Zip read error: {e}"))?;
        if file.is_dir() {
            continue;
        }
        let name = file.name().replace('\\', "/");
        let base = name.rsplit('/').next().unwrap_or(&name);
        let matched = want.iter().any(|w| {
            base.eq_ignore_ascii_case(w)
                || base.eq_ignore_ascii_case(&format!("{w}.exe"))
        });
        if !matched {
            continue;
        }
        let tool = want
            .iter()
            .find(|w| {
                base.eq_ignore_ascii_case(w)
                    || base.eq_ignore_ascii_case(&format!("{w}.exe"))
            })
            .map(|w| exe(w))
            .unwrap_or_else(|| base.to_string());
        let out_path = dest_dir.join(&tool);
        let mut outfile = File::create(&out_path).map_err(|e| e.to_string())?;
        copy(&mut file, &mut outfile).map_err(|e| e.to_string())?;
        set_executable(&out_path)?;
    }

    for w in want {
        let p = dest_dir.join(exe(w));
        if !p.exists() {
            return Err(format!("Archive did not contain {w}"));
        }
    }
    Ok(())
}

fn yt_dlp_url() -> &'static str {
    if cfg!(target_os = "windows") {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe"
    } else if cfg!(target_os = "macos") {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos"
    } else {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp"
    }
}

fn ffmpeg_zip_url() -> Result<&'static str, String> {
    // yt-dlp maintained static builds
    if cfg!(target_os = "windows") {
        Ok("https://github.com/yt-dlp/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip")
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            Ok("https://github.com/yt-dlp/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-macosarm64-gpl.zip")
        } else {
            Ok("https://github.com/yt-dlp/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-macos64-gpl.zip")
        }
    } else {
        Err("ffmpeg auto-install is supported on Windows and macOS only.".into())
    }
}

fn deno_zip_url() -> Result<&'static str, String> {
    if cfg!(target_os = "windows") {
        Ok("https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip")
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            Ok("https://github.com/denoland/deno/releases/latest/download/deno-aarch64-apple-darwin.zip")
        } else {
            Ok("https://github.com/denoland/deno/releases/latest/download/deno-x86_64-apple-darwin.zip")
        }
    } else {
        Err("Deno auto-install is supported on Windows and macOS only.".into())
    }
}

fn ensure_yt_dlp(dir: &Path) -> Result<PathBuf, String> {
    let local = dir.join(exe("yt-dlp"));
    if local.exists() {
        return Ok(local);
    }
    let bytes = http_get_bytes(yt_dlp_url())?;
    fs::write(&local, bytes).map_err(|e| e.to_string())?;
    set_executable(&local)?;
    Ok(local)
}

fn ensure_ffmpeg(dir: &Path) -> Result<PathBuf, String> {
    let ffmpeg = dir.join(exe("ffmpeg"));
    let ffprobe = dir.join(exe("ffprobe"));
    if ffmpeg.exists() && ffprobe.exists() {
        return Ok(dir.to_path_buf());
    }
    let url = ffmpeg_zip_url()?;
    let bytes = http_get_bytes(url)?;
    extract_zip_files(&bytes, dir, &["ffmpeg", "ffprobe"])?;
    Ok(dir.to_path_buf())
}

fn ensure_deno(dir: &Path) -> Result<PathBuf, String> {
    let local = dir.join(exe("deno"));
    if local.exists() {
        return Ok(local);
    }
    let url = deno_zip_url()?;
    let bytes = http_get_bytes(url)?;
    extract_zip_files(&bytes, dir, &["deno"])?;
    Ok(local)
}

/// Download any missing tools into the app data bin folder.
pub fn ensure_toolchain() -> Result<Toolchain, String> {
    let dir = bin_dir()?;
    let yt_dlp = ensure_yt_dlp(&dir)?;
    let ffmpeg_dir = ensure_ffmpeg(&dir)?;
    let deno = ensure_deno(&dir)?;
    Ok(Toolchain {
        yt_dlp,
        ffmpeg_dir,
        deno,
    })
}

pub fn tools_ready() -> bool {
    bin_dir()
        .ok()
        .map(|d| {
            d.join(exe("yt-dlp")).exists()
                && d.join(exe("ffmpeg")).exists()
                && d.join(exe("ffprobe")).exists()
                && d.join(exe("deno")).exists()
        })
        .unwrap_or(false)
}

pub fn yt_dlp_common_args(tools: &Toolchain) -> Vec<String> {
    let deno_spec = format!("deno:{}", tools.deno.to_string_lossy());
    let mut args = vec![
        "--no-playlist".into(),
        "--no-color".into(),
        "--newline".into(),
        "--ffmpeg-location".into(),
        tools.ffmpeg_dir.to_string_lossy().to_string(),
        "--js-runtimes".into(),
        deno_spec,
    ];
    if cfg!(target_os = "windows") {
        args.push("--windows-filenames".into());
    }
    args
}

/// Turn raw yt-dlp stderr into a short user-facing message.
pub fn user_facing_error(stderr: &str) -> String {
    let lower = stderr.to_lowercase();
    if lower.contains("ffmpeg") || lower.contains("ffprobe") {
        return "Could not finish converting the file. Close and reopen the app, then try again.".into();
    }
    if lower.contains("javascript runtime") || lower.contains("js runtime") {
        return "Download tools are still preparing. Wait a few seconds and try again.".into();
    }
    if lower.contains("sign in") || lower.contains("confirm you're not a bot") {
        return "YouTube asked for verification. Open the link in a browser, then try again.".into();
    }
    if lower.contains("private video") || lower.contains("login required") {
        return "This video is private or restricted.".into();
    }
    if lower.contains("network") || lower.contains("timed out") || lower.contains("unable to download") {
        return "Network error while downloading. Check your connection and try again.".into();
    }

    let useful: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| !l.starts_with("WARNING:"))
        .filter(|l| !l.contains("deprecated"))
        .collect();
    if useful.is_empty() {
        "Download failed. Please try again.".into()
    } else {
        format!("Download failed:\n{}", useful.join("\n"))
    }
}
