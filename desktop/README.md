# YouTube Download (Tauri)

Product UI + Rust backend for Windows and macOS.

```bash
npm install
npm run tauri dev    # needs Rust + platform WebView deps
npm run tauri build  # native installer for *this* OS only
```

## Enterprise behaviour (v0.2+)

- **Bundled tooling (auto-managed):** yt-dlp, ffmpeg/ffprobe, Deno — fetched once into app data; not left to the user PATH.
- **Silent processes:** Windows uses `CREATE_NO_WINDOW` (no CMD flash).
- **Temp isolation:** merge/extract happens in an app work folder; intermediates are deleted; only final MP4/MP3 lands in the save folder.
- **Live status:** step list + progress bar (preparing → downloading → joining picture/sound → saving), similar to common web downloaders.
- **Clear errors:** technical yt-dlp warnings are filtered into short user messages; incomplete `.f###` stream files are rejected.

Repo workflow `.github/workflows/tauri-release.yml` builds Windows + macOS on push to `main` (or manual run). User download page: https://aiandcyber.github.io/ytube-download/
