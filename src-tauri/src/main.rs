#![windows_subsystem = "windows"]

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::Manager;
use walkdir::WalkDir;

const IMAGE_EXT: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "apng", "gif", "webp", "avif", "bmp", "ico", "svg",
    "tif", "tiff", "heic", "heif", "jxl", "psd", "ai", "raw", "cr2", "cr3", "nef", "arw", "dng",
    "orf", "rw2",
];

const VIDEO_EXT: &[&str] = &[
    "mp4", "m4v", "mov", "webm", "mkv", "avi", "ogv", "ogg", "3gp", "wmv", "flv", "mpg", "mpeg",
    "ts", "m2ts",
];

const SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "target",
    "$RECYCLE.BIN",
    "System Volume Information",
];

#[derive(Serialize)]
struct Item {
    name: String,
    path: String,
    size: u64,
    mtime: u64,
    kind: String,
    ext: String,
}

#[derive(Serialize)]
struct Scan {
    name: String,
    items: Vec<Item>,
}

#[derive(Serialize)]
struct FolderScan {
    root: String,
    name: String,
    items: Vec<Item>,
}

/// 状态文件格式版本。
/// 0/缺失 = 旧版（只有 lastFolder），需要迁移一次；
/// 1 起不再用「folders 为空」判断是否需要迁移，避免用户删空目录后被 lastFolder 复活。
const LIB_VER: u8 = 2;

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
struct Library {
    folders: Vec<String>,
    selection: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_folder: Option<String>,
    #[serde(default)]
    ver: u8,
}

/// 所有会改写 state.json 的命令都串行执行。
/// 否则并发 remove/add 会各自读到旧快照再写回，把已删除的目录留在磁盘上
/// （实测三个并发 remove 最终磁盘仍残留条目）。
static LIB_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lib_guard() -> std::sync::MutexGuard<'static, ()> {
    LIB_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn ext_of(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => name[i + 1..].to_lowercase(),
        _ => String::new(),
    }
}

fn kind_of(ext: &str) -> &'static str {
    if IMAGE_EXT.contains(&ext) {
        "image"
    } else if VIDEO_EXT.contains(&ext) {
        "video"
    } else {
        "other"
    }
}

fn do_scan(path: &str) -> Result<Scan, String> {
    let root = PathBuf::from(path);
    if !root.is_dir() {
        return Err("目录不存在或不可访问".into());
    }

    let mut items: Vec<Item> = Vec::new();

    let walker = WalkDir::new(&root)
        .max_depth(24)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                return false;
            }
            if e.file_type().is_dir() && SKIP_DIRS.contains(&name.as_str()) {
                return false;
            }
            true
        });

    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let ext = ext_of(&name);
        let kind = kind_of(&ext);
        if kind == "other" {
            continue;
        }

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };

        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        items.push(Item {
            name,
            path: entry.path().to_string_lossy().to_string(),
            size: meta.len(),
            mtime,
            kind: kind.to_string(),
            ext,
        });
    }

    items.sort_by(|a, b| b.mtime.cmp(&a.mtime));

    let folder_name = root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string());

    Ok(Scan {
        name: folder_name,
        items,
    })
}

/* ---------------- 持久化 ---------------- */
fn state_file(app: &tauri::AppHandle) -> Option<PathBuf> {
    let dir = app.path().app_config_dir().ok()?;
    Some(dir.join("state.json"))
}

fn load_library(app: &tauri::AppHandle) -> Library {
    let mut lib = state_file(app)
        .and_then(|f| fs::read_to_string(f).ok())
        .and_then(|t| serde_json::from_str::<Library>(&t).ok())
        .unwrap_or_default();

    // 兼容只有 lastFolder 的旧状态：只迁移一次，迁移后写回版本号。
    // 不能再用「folders 为空」当判据——用户把目录全删掉时它同样是空的。
    let mut dirty = false;
    if lib.ver < LIB_VER {
        if lib.folders.is_empty() {
            if let Some(old) = lib.last_folder.clone() {
                if Path::new(&old).is_dir() {
                    lib.folders.push(old.clone());
                    lib.selection.push(old);
                }
            }
        }
        lib.ver = LIB_VER;
        dirty = true;
    }

    lib.folders.retain(|p| Path::new(p).is_dir());
    lib.folders.dedup();
    lib.selection.retain(|p| lib.folders.contains(p));

    if dirty {
        save_library(app, &lib);
    }
    lib
}

fn save_library(app: &tauri::AppHandle, lib: &Library) {
    if let Some(file) = state_file(app) {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(lib) {
            let _ = fs::write(file, text);
        }
    }
}

fn trim_path(p: &str) -> String {
    let mut s = p.trim().to_string();
    while s.len() > 3 && (s.ends_with('\\') || s.ends_with('/')) {
        s.pop();
    }
    s
}

/* ---------------- asset 协议访问范围 ---------------- */
/// 相册天然要读用户任意目录，所以白名单不能在 tauri.conf.json 里写死成 `**`，
/// 只能随「用户主动添加的目录」和缩略图缓存目录逐个放开。
/// 配置里的 scope 留空，这里补齐；进程重启后 scope 是空的，setup 里需要重建一次，
/// 否则上次添加的目录图片会全部加载失败。
fn allow_media_dir(app: &tauri::AppHandle, dir: &Path) {
    if dir.is_dir() {
        let _ = app.asset_protocol_scope().allow_directory(dir, true);
    }
}

fn allow_library_dirs(app: &tauri::AppHandle, lib: &Library) {
    for f in &lib.folders {
        allow_media_dir(app, Path::new(f));
    }
    // 缓存目录首次运行时还不存在，这里不能依赖它已创建（也不能用 is_dir 过滤），
    // 否则第一次启动的缩略图会全部加载失败，重启一次才恢复正常
    if let Some(dir) = thumbs_dir(app) {
        let _ = app.asset_protocol_scope().allow_directory(&dir, true);
    }
}

/* ---------------- 缩略图缓存 ---------------- */
const THUMB_MAX: u32 = 512;
const THUMB_QUALITY: u8 = 82;
/// 缩略图缓存格式版本。抽帧逻辑变了就 +1，启动时整体作废旧缓存
/// （v2：修复视频封面被写成纯黑图的问题）
const CACHE_VER: &str = "2";
const CACHE_VER_FILE: &str = ".version";

#[derive(Serialize)]
struct Thumb {
    path: String,
    dur: f64,
}

fn thumbs_dir(app: &tauri::AppHandle) -> Option<PathBuf> {
    Some(app.path().app_cache_dir().ok()?.join("thumbs"))
}

/// 视频封面旁边存一个 sidecar 记录时长，避免重启后徽标丢失
fn read_dur(out: &Path) -> f64 {
    let meta = out.with_extension("json");
    fs::read_to_string(meta)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("dur").and_then(|d| d.as_f64()))
        .unwrap_or(0.0)
}

fn write_dur(out: &Path, dur: f64) {
    if dur > 0.0 {
        let meta = out.with_extension("json");
        let _ = fs::write(meta, serde_json::json!({ "dur": dur }).to_string());
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 路径 + 修改时间 + 大小一起参与哈希：文件被替换后自动失效
fn thumb_key(path: &str, mtime: u64, size: u64) -> String {
    format!("{:016x}", fnv1a(format!("{}|{}|{}", path, mtime, size).as_bytes()))
}

fn exif_orientation(bytes: &[u8]) -> u32 {
    let mut cur = Cursor::new(bytes);
    match exif::Reader::new().read_from_container(&mut cur) {
        Ok(ex) => ex
            .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
            .and_then(|f| f.value.get_uint(0))
            .unwrap_or(1),
        Err(_) => 1,
    }
}

fn apply_orientation(img: image::DynamicImage, o: u32) -> image::DynamicImage {
    match o {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

fn make_thumb(src: &str, dst: &Path) -> bool {
    let bytes = match fs::read(src) {
        Ok(b) => b,
        Err(_) => return false,
    };
    let img = match image::load_from_memory(&bytes) {
        Ok(i) => i,
        Err(_) => return false,
    };
    let img = apply_orientation(img, exif_orientation(&bytes));
    let thumb = img.thumbnail(THUMB_MAX, THUMB_MAX);
    if let Some(parent) = dst.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut file = match fs::File::create(dst) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let rgb = thumb.to_rgb8();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, THUMB_QUALITY);
    enc.encode_image(&rgb).is_ok()
}

/// 缓存里可能残留旧逻辑生成的坏数据（例如纯黑的视频封面），
/// 版本号不一致就整目录清空，让缩略图重新生成一次
fn ensure_cache_ver(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    let marker = dir.join(CACHE_VER_FILE);
    let same = fs::read_to_string(&marker)
        .map(|s| s.trim() == CACHE_VER)
        .unwrap_or(false);
    if same {
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.file_name().map(|n| n != CACHE_VER_FILE).unwrap_or(false) {
                let _ = fs::remove_file(path);
            }
        }
    }
    let _ = fs::write(marker, CACHE_VER);
}

/// 30 天未更新的缓存文件在启动时清掉，避免无限增长
fn prune_thumbs(app: &tauri::AppHandle) {
    let dir = match thumbs_dir(app) {
        Some(d) => d,
        None => return,
    };
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    let cutoff = SystemTime::now() - Duration::from_secs(30 * 24 * 3600);
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() == CACHE_VER_FILE {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if modified < cutoff {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

/* ---------------- 命令 ---------------- */
#[tauri::command]
async fn pick_folders() -> Vec<String> {
    tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("选择要浏览的文件夹（可按住 Ctrl / Shift 多选）")
            .pick_folders()
            .map(|paths| {
                paths
                    .into_iter()
                    .map(|p| p.to_string_lossy().to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

#[tauri::command]
fn get_library(app: tauri::AppHandle) -> Library {
    let _g = lib_guard();
    load_library(&app)
}

/// 把一批目录并入库：去重、默认勾选、放开 asset 白名单。
/// 多选时只 load / save 一次，避免 N 次 IPC 与 N 次落盘。
fn merge_folders(app: &tauri::AppHandle, lib: &mut Library, paths: &[String]) {
    for raw in paths {
        let p = trim_path(raw);
        if Path::new(&p).is_dir() {
            // 先放开 asset 白名单，再落盘。目录已存在但未授权时，缩略图会因
            // asset 协议被拒而显示为空白。
            allow_media_dir(app, Path::new(&p));
            if !lib.folders.contains(&p) {
                lib.folders.push(p.clone());
            }
            if !lib.selection.contains(&p) {
                lib.selection.push(p.clone());
            }
        }
        lib.last_folder = Some(p);
    }
}

#[tauri::command]
fn add_folder(app: tauri::AppHandle, path: String) -> Library {
    let _g = lib_guard();
    let mut lib = load_library(&app);
    merge_folders(&app, &mut lib, std::slice::from_ref(&path));
    save_library(&app, &lib);
    lib
}

#[tauri::command]
fn add_folders(app: tauri::AppHandle, paths: Vec<String>) -> Library {
    let _g = lib_guard();
    let mut lib = load_library(&app);
    merge_folders(&app, &mut lib, &paths);
    save_library(&app, &lib);
    lib
}

#[tauri::command]
fn remove_folder(app: tauri::AppHandle, path: String) -> Library {
    let _g = lib_guard();
    let p = trim_path(&path);
    let mut lib = load_library(&app);
    lib.folders.retain(|f| f != &p);
    lib.selection.retain(|f| f != &p);
    save_library(&app, &lib);
    lib
}

#[tauri::command]
fn set_selection(app: tauri::AppHandle, paths: Vec<String>) -> Library {
    let _g = lib_guard();
    let mut lib = load_library(&app);
    lib.selection = paths
        .into_iter()
        .map(|p| trim_path(&p))
        .filter(|p| lib.folders.contains(p))
        .collect();
    save_library(&app, &lib);
    lib
}

#[tauri::command]
async fn scan_folders(paths: Vec<String>) -> Vec<FolderScan> {
    tauri::async_runtime::spawn_blocking(move || {
        paths
            .into_iter()
            .filter_map(|p| {
                do_scan(&p).ok().map(|s| FolderScan {
                    root: p,
                    name: s.name,
                    items: s.items,
                })
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

#[tauri::command]
async fn thumb(app: tauri::AppHandle, path: String, mtime: u64, size: u64, kind: String) -> Option<Thumb> {
    let dir = thumbs_dir(&app)?;
    let out = dir.join(format!("{}.jpg", thumb_key(&path, mtime, size)));

    if out.is_file() {
        return Some(Thumb {
            path: out.to_string_lossy().to_string(),
            dur: read_dur(&out),
        });
    }
    if kind != "image" {
        return None;
    }

    let src = path.clone();
    let dst = out.clone();
    let ok = tauri::async_runtime::spawn_blocking(move || make_thumb(&src, &dst))
        .await
        .unwrap_or(false);
    if !ok {
        return None;
    }
    Some(Thumb {
        path: out.to_string_lossy().to_string(),
        dur: 0.0,
    })
}

/// 网页端抽帧得到的视频封面，交给 Rust 落盘，下次启动直接命中缓存
#[tauri::command]
fn save_thumb(
    app: tauri::AppHandle,
    path: String,
    mtime: u64,
    size: u64,
    data_url: String,
    duration: f64,
) -> Option<Thumb> {
    use base64::Engine;
    let dir = thumbs_dir(&app)?;
    let out = dir.join(format!("{}.jpg", thumb_key(&path, mtime, size)));
    let b64 = data_url.split(',').nth(1)?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    if let Some(parent) = out.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&out, bytes).ok()?;
    write_dur(&out, duration);
    Some(Thumb {
        path: out.to_string_lossy().to_string(),
        dur: duration,
    })
}

#[tauri::command]
fn reveal(path: String) -> Result<(), String> {
    Command::new("explorer")
        .arg("/select,")
        .arg(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    // 不能用 `cmd /C start "" <path>`：cmd 会把文件名里的 & | ^ ( ) 当命令分隔符，
    // 一个叫 `a&calc.jpg` 的合法文件名就能让「原始文件」变成执行任意命令。
    // explorer 直接接收路径字符串，不经过 shell 解析。
    Command::new("explorer")
        .arg(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn main() {
    install_panic_log();

    tauri::Builder::default()
        .setup(|app| {
            let handle = app.handle().clone();
            /* asset scope 是运行时状态，重启后为空，按已保存的目录重建一次 */
            let lib = load_library(&handle);
            allow_library_dirs(&handle, &lib);

            /* 必须在任何 thumb 调用之前跑完，否则会先命中旧版坏缓存 */
            if let Some(dir) = thumbs_dir(&handle) {
                ensure_cache_ver(&dir);
            }
            std::thread::spawn(move || prune_thumbs(&handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            pick_folders,
            get_library,
            add_folder,
            add_folders,
            remove_folder,
            set_selection,
            scan_folders,
            thumb,
            save_thumb,
            reveal,
            open_path
        ])
        .run(tauri::generate_context!())
        .expect("error while running Lumen");
}

/// 已隐藏控制台，崩溃信息改写到 %APPDATA%\com.lumen.gallery\panic.log
fn install_panic_log() {
    let target = std::env::var("APPDATA")
        .ok()
        .map(|d| PathBuf::from(d).join("com.lumen.gallery").join("panic.log"));

    std::panic::set_hook(Box::new(move |info| {
        if let Some(path) = &target {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(path, format!("{}\n", info));
        }
    }));
}
