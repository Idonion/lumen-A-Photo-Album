# Lumen

一个轻量的本地图片 / 视频相册。基于 **Tauri 2 + Rust**，前端是一份零依赖的静态 HTML，没有打包步骤，安装包体积小、启动快。

> 设计前提：**只读取，不改动**。原文件不会被移动、复制、重命名或修改，Lumen 只负责扫出来给你看。

---

## 功能

**浏览**

- 多目录管理：左侧目录库可添加任意多个文件夹，勾选任意组合合并浏览，选择状态持久化
- 递归扫描（最大 24 层），自动跳过隐藏目录、`node_modules`、`.git`、`target`、`$RECYCLE.BIN`、`System Volume Information`
- 网格视图，瓦片尺寸 90–320px 无级调节
- 按修改时间分组（年-月），滚动时分组标题吸顶
- 排序：时间新→旧 / 旧→新 / 名称（中文数字感知）/ 文件大小
- 文件名实时搜索（防抖 180ms）、仅图片 / 仅视频筛选

**缩略图**

- 图片由 Rust 侧解码，最长边 512px、JPEG 质量 82，落盘缓存
- 缓存键 = `FNV-1a(路径 | 修改时间 | 大小)`，文件被替换后自动失效，不需手动清缓存
- 启动时清理 30 天未访问的缓存文件
- 读取 EXIF `Orientation` 并自动校正方向（手机竖拍不会躺倒）
- 懒加载：`IntersectionObserver` 提前 600px 预取，最多 3 个任务并发
- GIF / SVG / AVIF / JXL 交给浏览器直接渲染，避免二次转码掉帧或丢矢量

**视频**

- Rust 侧不具备视频解码能力，封面由网页 `<video>` 抽帧（取 10% 处、上限 560px），再回传 Rust 落盘
- 时长写入同名 `.json` sidecar，重启后角标不丢
- 悬停 180ms 后静音自动播放预览，移出立即停止并释放 `src`

**灯箱**

- 点击进入大图 / 视频播放，`在文件夹中显示`（仅桌面端）、`原始文件`（调系统默认程序打开）
- 键盘：`↑` `↓` 上一张 / 下一张，`←` `→` 视频快退 / 快进 5 秒，`空格` 播放暂停，`Esc` 关闭
- 全局：`Ctrl+O` 添加目录，`F5` 重新扫描

**网页模式**

同一份 `ui/index.html` 也能直接在浏览器里打开使用：走 `showDirectoryPicker()` 或拖拽文件夹进来，不依赖 Tauri，适合临时快速看图。桌面端会自动切到 Rust 通道，界面代码不需要区分。

---

## 技术栈

| 层 | 选型 |
| --- | --- |
| 壳 | Tauri 2（`protocol-asset` 开启，scope 按添加的目录逐个放行；CSP 为显式策略，阻断外部请求） |
| 后端 | Rust 2021，`walkdir` 遍历、`image` 解码、`kamadak-exif` 方向、`rfd` 目录选择、`base64` 回写封面 |
| 前端 | 原生 HTML + CSS + ES5 风格 JS，单文件，无框架、无构建 |
| 打包 | NSIS 安装包，`lto = "thin"`、`opt-level = "s"`、`strip`、`panic = "abort"` |

---

## 环境要求

- **Windows**（`reveal` 用 `explorer /select,`，`open_path` 用 `cmd /C start`，目前仅实现了 Windows 分支）
- Node.js 18+
- Rust 1.77+（`rust-version` 已锁定）
- WebView2 运行时（Win10 1803+ / Win11 一般已内置）

---

## 开发与构建

```bash
npm install          # 只装 @tauri-apps/cli
npm run dev          # tauri dev，热更新窗口
npm run build        # tauri build，产出 NSIS 安装包
```

构建产物在 `src-tauri/target/release/`，安装包在 `src-tauri/target/release/bundle/nsis/`。

如果只想改界面，直接双击 `ui/index.html` 在浏览器里验证即可，不必编译 Rust——但注意浏览器模式下没有缩略图缓存和 `在文件夹中显示`。

---

## 目录结构

```
lumen-A-Photo-Album/
├── package.json                  # 仅 tauri CLI 与 dev/build 两个脚本
├── src-tauri/
│   ├── Cargo.toml                # 依赖与 release 优化配置
│   ├── tauri.conf.json           # 窗口、asset 协议、NSIS 打包
│   ├── build.rs
│   ├── capabilities/default.json # 只授 core:default
│   ├── icons/icon.ico
│   └── src/main.rs               # 全部后端逻辑：扫描 / 缩略图 / 状态 / 系统调用
└── ui/
    └── index.html                # 全部界面、样式与逻辑，单文件
```

`frontendDist` 直接指向 `../ui`，因此没有前端构建环节，改完刷新即可。

---

## 数据落在哪

| 内容 | 路径 |
| --- | --- |
| 目录库（文件夹列表 + 勾选状态） | `%APPDATA%\com.lumen.gallery\state.json` |
| 缩略图缓存 | `%LOCALAPPDATA%\com.lumen.gallery\cache\thumbs\*.jpg` + 同名 `.json` |
| 崩溃日志 | `%APPDATA%\com.lumen.gallery\panic.log` |

托盘里没有「清空缓存」入口：直接删 `thumbs` 目录即可，下次浏览会按需重建。`state.json` 里的失效路径在加载时会被自动剔除。

---

## 后端命令

前端通过 `invoke` 调用，共 10 个：

| 命令 | 作用 |
| --- | --- |
| `pick_folder` | 弹出系统目录选择框（`spawn_blocking`，避免卡 UI） |
| `get_library` / `add_folder` / `remove_folder` / `set_selection` | 目录库读写，全部立即落盘 |
| `scan_folders` | 批量递归扫描，返回文件元信息，按 mtime 倒序 |
| `thumb` | 取图片缩略图，命中缓存直接返回，未命中则生成 |
| `save_thumb` | 接收网页抽出的视频封面（base64 data URL）并落盘 |
| `reveal` / `open_path` | 资源管理器中定位 / 用系统程序打开 |

---

## 已知限制

- **缩略图只能生成 `image` crate 已启用的格式**：JPEG、PNG、GIF、WebP、BMP、ICO、TIFF。`Cargo.toml` 里 `default-features = false` 且未开 `avif` / `tiff` 之外的解码器，所以 **HEIC / HEIF / RAW（CR2·NEF·ARW…）/ PSD / AI / JXL / SVG 会退化为扩展名占位块**，灯箱里同样无法预览，只能点「原始文件」交给系统程序。
- **视频封面依赖 WebView2 的解码能力**。没有系统解码器（部分 MKV、MOV 变体）时显示「预览不可用」，但文件本身仍可打开。
- **仅 Windows**。移植到 macOS / Linux 需要替换 `reveal` 与 `open_path` 的实现。
- 单文件 HTML 换取的是零构建成本，代价是 `index.html` 已接近 1200 行；继续加功能前建议先拆模块。
- 大目录（数万文件）首次扫描是同步阻塞在 `spawn_blocking` 里的，没有进度条，只有「正在扫描 N 个目录」。

---

## 许可

仓库暂未附带 LICENSE 文件。
