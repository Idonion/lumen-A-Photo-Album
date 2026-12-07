#![windows_subsystem = "windows"]

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{Emitter, Manager};
use walkdir::WalkDir;

const IMAGE_EXT: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "apng", "gif", "webp", "avif", "bmp", "ico", "svg", "tif",
    "tiff", "heic", "heif", "jxl", "psd", "ai", "raw", "cr2", "cr3", "nef", "arw", "dng", "orf",
    "rw2",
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
    skipped: usize,
    warning: Option<String>,
}

#[derive(Serialize)]
struct FolderScan {
    root: String,
    name: String,
    items: Vec<Item>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanIssue {
    root: String,
    code: String,
    message: String,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanBatch {
    scans: Vec<FolderScan>,
    errors: Vec<ScanIssue>,
    warnings: Vec<ScanIssue>,
    cancelled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderStatus {
    path: String,
    available: bool,
}

/// 扫描进度通过 Tauri 事件推给前端。每个目录每个事件带当前目录已发现数量，
/// 前端只接受当前 scanId 的事件，旧扫描的迟到进度不会改界面。
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanProgress {
    scan_id: String,
    folder: String,
    folder_index: usize,
    folder_count: usize,
    files: usize,
    phase: String,
}

static SCAN_TASKS: LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LibraryView {
    folders: Vec<String>,
    selection: Vec<String>,
    warning: Option<String>,
}

struct LoadedLibrary {
    lib: Library,
    warning: Option<String>,
}

/// 只保存一次目录选择器返回的路径，add_* 命令只能消费这些路径。
/// 这样即使渲染端被控制，也不能直接调用 add_folder("C:\\") 扩大授权范围。
static PENDING_PICKS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
/// 已授权的规范化根目录。启动、添加、移除后刷新。
static AUTH_ROOTS: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static AUTH_EPOCH: AtomicU64 = AtomicU64::new(0);
static LIB_WARNING: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
static LIB_READ_ONLY: AtomicBool = AtomicBool::new(false);
static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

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

fn do_scan(
    path: &str,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(usize),
) -> Result<Option<Scan>, String> {
    let root = PathBuf::from(path);
    if !root.is_dir() {
        return Err("目录不存在或当前不可访问".into());
    }

    let mut items: Vec<Item> = Vec::new();
    let mut skipped = 0usize;
    let mut warning: Option<String> = None;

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
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                skipped += 1;
                if warning.is_none() {
                    warning = Some(e.to_string());
                }
                continue;
            }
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
            Err(e) => {
                skipped += 1;
                if warning.is_none() {
                    warning = Some(e.to_string());
                }
                continue;
            }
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
        if items.len().is_multiple_of(256) {
            progress(items.len());
        }
    }

    if cancelled.load(Ordering::Relaxed) {
        return Ok(None);
    }

    items.sort_by_key(|a| std::cmp::Reverse(a.mtime));

    let folder_name = root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string());

    Ok(Some(Scan {
        name: folder_name,
        items,
        skipped,
        warning,
    }))
}

/* ---------------- 持久化 ---------------- */
fn state_file(app: &tauri::AppHandle) -> Option<PathBuf> {
    let dir = app.path().app_config_dir().ok()?;
    Some(dir.join("state.json"))
}

fn state_backup_file(file: &Path) -> PathBuf {
    file.with_extension("json.bak")
}

fn temp_file(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()))
}

/// 同目录临时文件写完并 fsync 后原子替换，避免崩溃/断电留下半份 JSON 或 JPEG。
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("无法创建目录 {}：{e}", parent.display()))?;
    }
    let tmp = temp_file(path);
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("无法原子写入 {}：{e}", path.display()))
}

fn preserve_corrupt_state(file: &Path) -> Option<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let dest = file.with_file_name(format!("state.corrupt-{stamp}-{seq}.json"));
    if fs::rename(file, &dest).is_ok() {
        return Some(dest);
    }
    if fs::copy(file, &dest).is_ok() {
        let _ = fs::remove_file(file);
        return Some(dest);
    }
    None
}

fn read_library_file(file: &Path) -> Result<Library, String> {
    let text = fs::read_to_string(file).map_err(|e| e.to_string())?;
    serde_json::from_str::<Library>(&text).map_err(|e| e.to_string())
}

fn note_library_warning(warning: Option<String>) {
    if let Some(text) = warning {
        *LIB_WARNING.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
    }
}

fn take_library_warning() -> Option<String> {
    LIB_WARNING.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn load_library(app: &tauri::AppHandle) -> LoadedLibrary {
    let mut warning = None;
    let mut read_only = false;
    let mut lib = match state_file(app) {
        Some(file) if file.is_file() => match read_library_file(&file) {
            Ok(lib) => lib,
            Err(err) => {
                let preserved = preserve_corrupt_state(&file);
                let backup = state_backup_file(&file);
                let recovered = read_library_file(&backup).ok();
                let detail = preserved
                    .as_ref()
                    .map(|p| format!("损坏文件已保留为 {}", p.display()))
                    .unwrap_or_else(|| "损坏文件无法保留".into());
                match recovered {
                    Some(recovered) => {
                        if let Ok(text) = serde_json::to_vec(&recovered) {
                            let _ = atomic_write(&file, &text);
                        }
                        warning = Some(format!(
                            "state.json 读取失败（{err}），已从备份恢复；{detail}"
                        ));
                        recovered
                    }
                    None => {
                        warning = Some(format!("state.json 读取失败（{err}）；{detail}"));
                        Library::default()
                    }
                }
            }
        },
        _ => Library::default(),
    };

    /* 目录是否在线是运行时状态，绝不在这里裁剪 folders；否则移动硬盘/NAS 暂离线会被永久移出库。 */
    for path in &mut lib.folders {
        *path = trim_path(path);
    }
    let mut seen = HashSet::new();
    lib.folders
        .retain(|p| !p.is_empty() && seen.insert(path_key(p)));

    // 兼容只有 lastFolder 的旧状态：只迁移一次；旧路径即使当前离线也保留。
    let mut dirty = false;
    if lib.ver < LIB_VER {
        if lib.folders.is_empty() {
            if let Some(old) = lib.last_folder.clone() {
                let old = trim_path(&old);
                if !old.is_empty() {
                    lib.folders.push(old.clone());
                    lib.selection.push(old);
                }
            }
        }
        lib.ver = LIB_VER;
        dirty = true;
    } else if lib.ver > LIB_VER {
        read_only = true;
        warning = Some(format!(
            "state.json 版本 {} 高于当前支持的 {LIB_VER}，请升级 Lumen 后再修改目录。",
            lib.ver
        ));
    }

    let folder_keys: HashSet<String> = lib.folders.iter().map(|p| path_key(p)).collect();
    let mut selected = HashSet::new();
    lib.selection
        .retain(|p| folder_keys.contains(&path_key(p)) && selected.insert(path_key(p)));

    LIB_READ_ONLY.store(read_only, Ordering::SeqCst);
    if dirty {
        if let Err(err) = save_library(app, &lib) {
            warning = Some(format!("状态文件迁移后保存失败：{err}"));
        }
    }
    note_library_warning(warning.clone());
    LoadedLibrary { lib, warning }
}

fn library_view(lib: &Library, warning: Option<String>) -> LibraryView {
    let pending = take_library_warning();
    LibraryView {
        folders: lib.folders.clone(),
        selection: lib.selection.clone(),
        warning: warning.or(pending),
    }
}

fn save_library(app: &tauri::AppHandle, lib: &Library) -> Result<(), String> {
    if LIB_READ_ONLY.load(Ordering::SeqCst) {
        return Err("状态文件由更高版本的 Lumen 创建，当前版本拒绝覆盖".into());
    }
    let file = state_file(app).ok_or_else(|| "无法取得应用配置目录".to_string())?;
    let text = serde_json::to_vec(lib).map_err(|e| format!("状态序列化失败：{e}"))?;
    if file.is_file() {
        let _ = fs::copy(&file, state_backup_file(&file));
    }
    atomic_write(&file, &text)
}

fn trim_path(p: &str) -> String {
    let mut s = p.trim().to_string();
    while s.len() > 3 && (s.ends_with('\\') || s.ends_with('/')) {
        s.pop();
    }
    s
}

/* ---------------- 路径授权 ---------------- */
fn path_key(path: &str) -> String {
    trim_path(path).replace('/', "\\").to_lowercase()
}

fn same_path(a: &str, b: &str) -> bool {
    path_key(a) == path_key(b)
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

fn path_is_within(child: &Path, root: &Path) -> bool {
    let child = path_string(child);
    let root = path_string(root);
    let root = root.trim_end_matches('\\');
    child == root || child.starts_with(&format!("{root}\\"))
}

fn canonical_existing(path: &str) -> Result<PathBuf, String> {
    fs::canonicalize(path).map_err(|_| "路径不存在或当前不可访问".to_string())
}

fn compute_auth_roots(lib: &Library) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for folder in &lib.folders {
        if let Ok(root) = fs::canonicalize(folder) {
            if !roots.iter().any(|r| path_string(r) == path_string(&root)) {
                roots.push(root);
            }
        }
    }
    roots
}

fn set_auth_roots(roots: Vec<PathBuf>) {
    *AUTH_ROOTS.lock().unwrap_or_else(|e| e.into_inner()) = roots;
    AUTH_EPOCH.fetch_add(1, Ordering::SeqCst);
}

fn refresh_authorized_roots_from(lib: &Library) {
    set_auth_roots(compute_auth_roots(lib));
}

fn auth_epoch() -> u64 {
    AUTH_EPOCH.load(Ordering::SeqCst)
}

fn remember_authorized_root(root: &Path, epoch: u64) {
    if auth_epoch() != epoch {
        return;
    }
    let mut roots = AUTH_ROOTS.lock().unwrap_or_else(|e| e.into_inner());
    if !roots.iter().any(|r| path_string(r) == path_string(root)) {
        roots.push(root.to_path_buf());
    }
}

/// 自定义命令不信任前端提交的任意路径；只有规范化后位于已授权根目录内才放行。
fn authorize_media_path(raw: &str) -> Result<PathBuf, String> {
    let child = canonical_existing(raw)?;
    let roots = AUTH_ROOTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if roots.iter().any(|root| path_is_within(&child, root)) {
        Ok(child)
    } else {
        Err("路径不在已添加的目录范围内".into())
    }
}

fn set_pending_picks(paths: &[String]) {
    let mut pending = PENDING_PICKS.lock().unwrap_or_else(|e| e.into_inner());
    pending.clear();
    for path in paths {
        if Path::new(path).is_dir() {
            pending.insert(path_key(path));
        }
    }
}

/// 目录只能来自系统选择器的返回值，并且授权只能消费一次。
fn consume_picked_paths(paths: &[String]) -> Result<(), String> {
    let keys: Vec<String> = paths.iter().map(|p| path_key(p)).collect();
    let mut pending = PENDING_PICKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(missing) = keys.iter().find(|key| !pending.contains(*key)) {
        return Err(format!("目录未通过系统选择器授权：{missing}"));
    }
    for key in keys {
        pending.remove(&key);
    }
    Ok(())
}

/* ---------------- asset 协议访问范围 ---------------- */
/// 相册天然要读用户任意目录，所以白名单不能在 tauri.conf.json 里写死成 `**`，
/// 只能随「用户主动添加的目录」和缩略图缓存目录逐个放开。
/// 配置里的 scope 留空，这里补齐；进程重启后 scope 是空的，setup 里需要重建一次，
/// 否则上次添加的目录图片会全部加载失败。
fn allow_media_dir(app: &tauri::AppHandle, dir: &Path) {
    // scope 只记录路径规则，不要求目录此刻存在；这样移动硬盘/NAS 恢复后不需要重启。
    let _ = app.asset_protocol_scope().allow_directory(dir, true);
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
/// 磁盘缓存总容量上限。超过后按最后使用时间淘汰，避免浏览大相册无限占盘。
const CACHE_MAX_BYTES: u64 = 1024 * 1024 * 1024;
const CACHE_PRUNE_EVERY: u64 = 400;
static CACHE_WRITES: AtomicU64 = AtomicU64::new(0);
static CACHE_PRUNE_RUNNING: AtomicBool = AtomicBool::new(false);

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
        let text = serde_json::json!({ "dur": dur }).to_string();
        let _ = atomic_write(&meta, text.as_bytes());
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
    format!(
        "{:016x}",
        fnv1a(format!("{}|{}|{}", path, mtime, size).as_bytes())
    )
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
    let rgb = thumb.to_rgb8();
    let mut encoded = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, THUMB_QUALITY);
    if enc.encode_image(&rgb).is_err() {
        return false;
    }
    atomic_write(dst, &encoded).is_ok()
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
            if path
                .file_name()
                .map(|n| n != CACHE_VER_FILE)
                .unwrap_or(false)
            {
                let _ = fs::remove_file(path);
            }
        }
    }
    let _ = atomic_write(&marker, CACHE_VER.as_bytes());
}

/// 缓存命中时刷新文件时间，使 30 天清理真正按“最后使用”而不是“首次生成”判断。
fn touch_thumb(path: &Path) {
    let now = SystemTime::now();
    for p in [path.to_path_buf(), path.with_extension("json")] {
        if let Ok(file) = fs::OpenOptions::new().write(true).open(&p) {
            let _ = file.set_times(fs::FileTimes::new().set_modified(now));
        }
    }
}

fn remove_thumb_pair(path: &Path) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(path.with_extension("json"));
}

/// 启动时和周期清理：删除 30 天未使用的缩略图，并把总量压到 CACHE_MAX_BYTES 以下。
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
    let mut thumbs: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jpg") {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        let side_bytes = fs::metadata(path.with_extension("json"))
            .map(|m| m.len())
            .unwrap_or(0);
        let bytes = meta.len() + side_bytes;
        if modified < cutoff {
            remove_thumb_pair(&path);
            continue;
        }
        total += bytes;
        thumbs.push((modified, bytes, path));
    }

    if total <= CACHE_MAX_BYTES {
        return;
    }
    thumbs.sort_by_key(|item| item.0);
    for (_, bytes, path) in thumbs {
        if total <= CACHE_MAX_BYTES {
            break;
        }
        remove_thumb_pair(&path);
        total = total.saturating_sub(bytes);
    }
}

fn schedule_prune(app: &tauri::AppHandle) {
    if CACHE_PRUNE_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let handle = app.clone();
    std::thread::spawn(move || {
        prune_thumbs(&handle);
        CACHE_PRUNE_RUNNING.store(false, Ordering::Release);
    });
}

fn note_cache_write(app: &tauri::AppHandle) {
    let count = CACHE_WRITES.fetch_add(1, Ordering::Relaxed) + 1;
    if count.is_multiple_of(CACHE_PRUNE_EVERY) {
        schedule_prune(app);
    }
}

/* ---------------- 命令 ---------------- */
#[tauri::command]
async fn pick_folders() -> Vec<String> {
    let paths = tauri::async_runtime::spawn_blocking(|| {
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
    .unwrap_or_default();
    set_pending_picks(&paths);
    paths
}

#[tauri::command]
fn get_library(app: tauri::AppHandle) -> Result<LibraryView, String> {
    let _g = lib_guard();
    let loaded = load_library(&app);
    Ok(library_view(&loaded.lib, loaded.warning))
}

/// 把一批目录并入库：去重、默认勾选、放开 asset 白名单。
/// 多选时只 load / save 一次，避免 N 次 IPC 与 N 次落盘。
fn merge_folders(
    app: &tauri::AppHandle,
    lib: &mut Library,
    paths: &[String],
) -> Result<(), String> {
    for raw in paths {
        let p = trim_path(raw);
        if !Path::new(&p).is_dir() {
            return Err(format!("目录不存在或当前不可访问：{p}"));
        }
        // 先放开 asset 白名单，再落盘。目录已存在但未授权时，缩略图会因
        // asset 协议被拒而显示为空白。
        allow_media_dir(app, Path::new(&p));
        let existing = lib.folders.iter().find(|f| same_path(f, &p)).cloned();
        let actual = match existing {
            Some(path) => path,
            None => {
                lib.folders.push(p.clone());
                p
            }
        };
        if !lib.selection.iter().any(|s| same_path(s, &actual)) {
            lib.selection.push(actual.clone());
        }
        lib.last_folder = Some(actual);
    }
    Ok(())
}

#[tauri::command]
fn add_folder(app: tauri::AppHandle, path: String) -> Result<LibraryView, String> {
    let _g = lib_guard();
    consume_picked_paths(std::slice::from_ref(&path))?;
    let loaded = load_library(&app);
    let mut lib = loaded.lib;
    merge_folders(&app, &mut lib, std::slice::from_ref(&path))?;
    save_library(&app, &lib)?;
    refresh_authorized_roots_from(&lib);
    Ok(library_view(&lib, loaded.warning))
}

#[tauri::command]
fn add_folders(app: tauri::AppHandle, paths: Vec<String>) -> Result<LibraryView, String> {
    let _g = lib_guard();
    consume_picked_paths(&paths)?;
    let loaded = load_library(&app);
    let mut lib = loaded.lib;
    merge_folders(&app, &mut lib, &paths)?;
    save_library(&app, &lib)?;
    refresh_authorized_roots_from(&lib);
    Ok(library_view(&lib, loaded.warning))
}

#[tauri::command]
fn remove_folder(app: tauri::AppHandle, path: String) -> Result<LibraryView, String> {
    let _g = lib_guard();
    let p = trim_path(&path);
    let loaded = load_library(&app);
    let mut lib = loaded.lib;
    lib.folders.retain(|f| !same_path(f, &p));
    lib.selection.retain(|f| !same_path(f, &p));
    save_library(&app, &lib)?;
    refresh_authorized_roots_from(&lib);
    Ok(library_view(&lib, loaded.warning))
}

#[tauri::command]
fn set_selection(app: tauri::AppHandle, paths: Vec<String>) -> Result<LibraryView, String> {
    let _g = lib_guard();
    let loaded = load_library(&app);
    let mut lib = loaded.lib;
    lib.selection = paths
        .into_iter()
        .map(|p| trim_path(&p))
        .filter(|p| lib.folders.iter().any(|f| same_path(f, p)))
        .collect();
    save_library(&app, &lib)?;
    Ok(library_view(&lib, loaded.warning))
}

#[tauri::command]
async fn folder_status(app: tauri::AppHandle) -> Vec<FolderStatus> {
    let folders = {
        let _g = lib_guard();
        load_library(&app).lib.folders
    };
    tauri::async_runtime::spawn_blocking(move || {
        folders
            .into_iter()
            .map(|path| FolderStatus {
                available: Path::new(&path).is_dir(),
                path,
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default()
}

#[tauri::command]
fn cancel_scan(scan_id: String) {
    if let Some(flag) = SCAN_TASKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&scan_id)
    {
        flag.store(true, Ordering::Relaxed);
    }
}

#[tauri::command]
async fn scan_folders(app: tauri::AppHandle, scan_id: String, paths: Vec<String>) -> ScanBatch {
    let (allowed_keys, root_epoch) = {
        let _g = lib_guard();
        let loaded = load_library(&app);
        let keys = loaded
            .lib
            .folders
            .iter()
            .map(|path| path_key(path))
            .collect::<HashSet<_>>();
        (keys, auth_epoch())
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    SCAN_TASKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(scan_id.clone(), cancelled.clone());

    tauri::async_runtime::spawn_blocking(move || {
        let folder_count = paths.len();
        let mut batch = ScanBatch::default();

        for (index, raw_path) in paths.into_iter().enumerate() {
            if cancelled.load(Ordering::Relaxed) || auth_epoch() != root_epoch {
                batch.cancelled = true;
                break;
            }
            let path = trim_path(&raw_path);
            let folder = Path::new(&path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| path.clone());

            if !allowed_keys.contains(&path_key(&path)) {
                batch.errors.push(ScanIssue {
                    root: path,
                    code: "unauthorized".into(),
                    message: "路径不在已添加的目录库中".into(),
                });
                continue;
            }

            let canonical = match canonical_existing(&path) {
                Ok(p) => p,
                Err(message) => {
                    batch.errors.push(ScanIssue {
                        root: path,
                        code: "offline".into(),
                        message,
                    });
                    continue;
                }
            };
            allow_media_dir(&app, Path::new(&path));
            remember_authorized_root(&canonical, root_epoch);

            let _ = app.emit(
                "lumen-scan-progress",
                ScanProgress {
                    scan_id: scan_id.clone(),
                    folder: folder.clone(),
                    folder_index: index + 1,
                    folder_count,
                    files: 0,
                    phase: "scanning".into(),
                },
            );

            let result = do_scan(&path, &cancelled, |files| {
                let _ = app.emit(
                    "lumen-scan-progress",
                    ScanProgress {
                        scan_id: scan_id.clone(),
                        folder: folder.clone(),
                        folder_index: index + 1,
                        folder_count,
                        files,
                        phase: "scanning".into(),
                    },
                );
            });

            match result {
                Ok(Some(scan)) => {
                    let _ = app.emit(
                        "lumen-scan-progress",
                        ScanProgress {
                            scan_id: scan_id.clone(),
                            folder: folder.clone(),
                            folder_index: index + 1,
                            folder_count,
                            files: scan.items.len(),
                            phase: "folder-done".into(),
                        },
                    );
                    if let Some(message) = scan.warning {
                        batch.warnings.push(ScanIssue {
                            root: path.clone(),
                            code: "partial".into(),
                            message: format!(
                                "{} 个文件系统条目无法读取；首个错误：{message}",
                                scan.skipped
                            ),
                        });
                    }
                    batch.scans.push(FolderScan {
                        root: path,
                        name: scan.name,
                        items: scan.items,
                    });
                }
                Ok(None) => {
                    batch.cancelled = true;
                    break;
                }
                Err(message) => {
                    batch.errors.push(ScanIssue {
                        root: path,
                        code: "io".into(),
                        message,
                    });
                }
            }
        }

        SCAN_TASKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&scan_id);
        batch
    })
    .await
    .unwrap_or_else(|err| ScanBatch {
        errors: vec![ScanIssue {
            root: String::new(),
            code: "internal".into(),
            message: err.to_string(),
        }],
        ..ScanBatch::default()
    })
}

#[tauri::command]
async fn thumb(
    app: tauri::AppHandle,
    path: String,
    mtime: u64,
    size: u64,
    kind: String,
) -> Option<Thumb> {
    let source = authorize_media_path(&path).ok()?;
    let dir = thumbs_dir(&app)?;
    let out = dir.join(format!("{}.jpg", thumb_key(&path, mtime, size)));

    if out.is_file() {
        touch_thumb(&out);
        return Some(Thumb {
            path: out.to_string_lossy().to_string(),
            dur: read_dur(&out),
        });
    }
    if kind != "image" {
        return None;
    }

    let src = source.to_string_lossy().to_string();
    let dst = out.clone();
    let ok = tauri::async_runtime::spawn_blocking(move || make_thumb(&src, &dst))
        .await
        .unwrap_or(false);
    if !ok {
        return None;
    }
    note_cache_write(&app);
    Some(Thumb {
        path: out.to_string_lossy().to_string(),
        dur: 0.0,
    })
}

/// 网页端抽帧得到的视频封面，交给 Rust 落盘，下次启动直接命中缓存
#[tauri::command]
async fn save_thumb(
    app: tauri::AppHandle,
    path: String,
    mtime: u64,
    size: u64,
    data_url: String,
    duration: f64,
) -> Option<Thumb> {
    if data_url.len() > 32 * 1024 * 1024 {
        return None;
    }
    authorize_media_path(&path).ok()?;
    let dir = thumbs_dir(&app)?;
    tauri::async_runtime::spawn_blocking(move || -> Option<Thumb> {
        use base64::Engine;
        let out = dir.join(format!("{}.jpg", thumb_key(&path, mtime, size)));
        let b64 = data_url.split(',').nth(1)?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
        atomic_write(&out, &bytes).ok()?;
        write_dur(&out, duration);
        note_cache_write(&app);
        Some(Thumb {
            path: out.to_string_lossy().to_string(),
            dur: duration,
        })
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
fn reveal(_app: tauri::AppHandle, path: String) -> Result<(), String> {
    authorize_media_path(&path)?;
    Command::new("explorer")
        .arg("/select,")
        .arg(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn open_path(_app: tauri::AppHandle, path: String) -> Result<(), String> {
    authorize_media_path(&path)?;
    // 不能用 `cmd /C start "" <path>`：cmd 会把文件名里的 & | ^ ( ) 当命令分隔符，
    // 一个叫 `a&calc.jpg` 的合法文件名就能让「原始文件」变成执行任意命令。
    // explorer 直接接收路径字符串，不经过 shell 解析。
    Command::new("explorer")
        .arg(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// 弹出 Windows 原生「打开方式」对话框，让用户临时选一个程序打开该文件。
/// 不修改文件关联，也不写注册表。
#[tauri::command]
async fn open_with(app: tauri::AppHandle, path: String) -> Result<(), String> {
    let target = authorize_media_path(&path)?;
    if target.is_dir() {
        return Err("「打开方式」仅适用于文件".into());
    }
    // 必须用用户给的原始路径：canonicalize 在 Windows 上会带 `\\?\` 前缀，
    // 部分 shell 接口不认这种扩展路径，对话框会静默不出现。
    let launch = path;

    // 带上主窗口句柄，否则对话框可能弹到 Lumen 窗口后面，看起来像「没反应」。
    // 句柄转成 isize 传进阻塞线程：裸指针不是 Send，窗口句柄只是个整数值。
    #[cfg(windows)]
    let parent = app
        .get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize)
        .unwrap_or(0);
    #[cfg(not(windows))]
    let parent = 0isize;

    // SHOpenWithDialog 在用户关掉对话框前不会返回，放到阻塞线程避免卡住 IPC 主线程
    tauri::async_runtime::spawn_blocking(move || shell_open_with_dialog(Path::new(&launch), parent))
        .await
        .map_err(|e| e.to_string())?
}

/// `SHOpenWithDialog`：Windows Vista 起专门用于「打开方式」的接口，支持 Unicode 路径。
/// 不用 `ShellExecuteW("openas")`（部分文件类型返回 SE_ERR_NOASSOC），
/// 也不用 `rundll32 shell32.dll,OpenAs_RunDLL`（ANSI 入口，中文路径易失效，且常被安全软件拦）。
#[cfg(windows)]
fn shell_open_with_dialog(path: &Path, parent: isize) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHOpenWithDialog, OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO,
    };

    let file: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0u16))
        .collect();
    let info = OPENASINFO {
        pcszFile: file.as_ptr(),
        pcszClass: std::ptr::null(),
        oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC,
    };

    let hwnd = parent as *mut std::ffi::c_void;
    let hr = unsafe { SHOpenWithDialog(hwnd, &info) };
    if hr >= 0 {
        return Ok(());
    }

    // 用户在对话框里点了取消，不算失败
    const HR_CANCELLED: i32 = 0x8007_04C7u32 as i32;
    if hr == HR_CANCELLED {
        return Ok(());
    }
    Err(format!(
        "系统没有打开「打开方式」对话框（HRESULT 0x{:08X}）",
        hr as u32
    ))
}

#[cfg(not(windows))]
fn shell_open_with_dialog(_path: &Path, _parent: isize) -> Result<(), String> {
    Err("「打开方式」目前仅实现了 Windows 分支".into())
}

fn main() {
    install_panic_log();

    tauri::Builder::default()
        .setup(|app| {
            let handle = app.handle().clone();
            /* asset scope 是运行时状态，重启后为空，按已保存的目录重建一次 */
            let loaded = load_library(&handle);
            allow_library_dirs(&handle, &loaded.lib);
            refresh_authorized_roots_from(&loaded.lib);

            /* 必须在任何 thumb 调用之前跑完，否则会先命中旧版坏缓存 */
            if let Some(dir) = thumbs_dir(&handle) {
                ensure_cache_ver(&dir);
            }
            schedule_prune(&handle);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            pick_folders,
            get_library,
            folder_status,
            add_folder,
            add_folders,
            remove_folder,
            set_selection,
            scan_folders,
            cancel_scan,
            thumb,
            save_thumb,
            reveal,
            open_path,
            open_with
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

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("lumen-test-{name}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path).expect("create scratch dir");
        path
    }

    #[test]
    fn atomic_write_replaces_existing_file() {
        let dir = scratch("atomic");
        let file = dir.join("state.json");
        atomic_write(&file, b"first").expect("first write");
        atomic_write(&file, b"second").expect("replace write");
        assert_eq!(fs::read_to_string(&file).expect("read back"), "second");
        let names = fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["state.json"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_boundaries_are_case_insensitive_and_component_safe() {
        let root = Path::new(r"C:\Users\A\Photos");
        assert!(path_is_within(
            Path::new(r"c:\users\a\photos\2026\a.jpg"),
            root
        ));
        assert!(path_is_within(Path::new(r"C:\Users\A\Photos"), root));
        assert!(!path_is_within(
            Path::new(r"C:\Users\A\Photos2\a.jpg"),
            root
        ));
        assert!(!path_is_within(
            Path::new(r"C:\Users\A\Photos-backup\a.jpg"),
            root
        ));
    }

    #[test]
    fn path_key_normalizes_separators_and_trailing_slash() {
        assert_eq!(
            path_key(r"C:/Users/A/Photos/"),
            path_key(r"c:\users\a\photos")
        );
    }

    #[test]
    fn picked_paths_are_authorized_once() {
        let dir = scratch("picks");
        let path = dir.to_string_lossy().to_string();
        set_pending_picks(std::slice::from_ref(&path));
        assert!(consume_picked_paths(std::slice::from_ref(&path)).is_ok());
        assert!(consume_picked_paths(&[path]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_state_is_preserved() {
        let dir = scratch("corrupt");
        let file = dir.join("state.json");
        fs::write(&file, b"{not json").expect("write corrupt state");
        assert!(read_library_file(&file).is_err());
        let preserved = preserve_corrupt_state(&file).expect("preserve corrupt state");
        assert!(!file.exists());
        assert_eq!(
            fs::read_to_string(&preserved).expect("read preserved"),
            "{not json"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_paths_must_be_inside_authorized_root() {
        let root = scratch("auth-root");
        let outside = scratch("auth-outside");
        let inside_file = root.join("photo.jpg");
        let outside_file = outside.join("secret.jpg");
        fs::write(&inside_file, b"x").expect("write inside");
        fs::write(&outside_file, b"x").expect("write outside");
        set_auth_roots(vec![fs::canonicalize(&root).expect("canonical root")]);

        assert!(authorize_media_path(&inside_file.to_string_lossy()).is_ok());
        assert!(authorize_media_path(&outside_file.to_string_lossy()).is_err());
        set_auth_roots(Vec::new());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}
