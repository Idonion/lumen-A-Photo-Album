# Lumen

一个轻量的本地图片 / 视频相册。基于 **Tauri 2 + Rust**，前端是一份零依赖的静态 HTML，没有打包步骤，安装包体积小、启动快。

> 设计前提：**只读取，不改动**。原文件不会被移动、复制、重命名或修改，Lumen 只负责扫出来给你看。

当前版本：**1.2.2**（Windows x64，NSIS 安装包）

---

## 功能

**浏览**

- 多目录管理：左侧目录库可添加任意多个文件夹，勾选任意组合合并浏览，选择状态持久化
- 移动硬盘 / 网络共享暂时离线时保留目录路径配置并标记为“离线”，不会自动从目录库删除，也不会复制原文件
- 递归扫描（最大 24 层），自动跳过隐藏目录、`node_modules`、`.git`、`target`、`$RECYCLE.BIN`、`System Volume Information`
- 网格视图，瓦片尺寸 90–320px 无级调节；窗口化渲染，只创建视口附近的瓦片
- 按修改时间分组（年-月），滚动时分组标题吸顶
- 扫描进度实时显示，切换目录会取消上一次扫描的后台遍历
- 排序：时间新→旧 / 旧→新 / 名称（中文数字感知）/ 文件大小
- 文件名实时搜索（防抖 180ms）、仅图片 / 仅视频筛选

**缩略图**

- 图片由 Rust 侧解码，最长边 512px、JPEG 质量 82，落盘缓存
- 缓存键 = `FNV-1a(路径 | 修改时间 | 大小)`，文件被替换后自动失效，不需手动清缓存
- 缓存命中会刷新使用时间；定期清理 30 天未使用文件，磁盘总量上限 1 GiB
- 读取 EXIF `Orientation` 并自动校正方向（手机竖拍不会躺倒）
- 懒加载：`IntersectionObserver` 提前 600px 预取，图片和视频抽帧共享最多 3 个并发任务
- GIF / SVG / AVIF 交给浏览器直接渲染，避免二次转码掉帧或丢矢量（JXL 视 WebView2 支持情况而定）

**视频**

- Rust 侧不具备视频解码能力，封面由网页 `<video>` 在多个时间点抽帧评分（上限 560px），再回传 Rust 落盘
- 时长写入同名 `.json` sidecar，重启后角标不丢
- 悬停 180ms 后静音自动播放预览，移出立即停止并释放 `src`

**右键菜单（桌面端）**

- 图片 / 视频瓦片右键：`查看大图`、`用资源管理器打开`（在资源管理器中定位该文件）、`打开方式…`（Windows 原生选择程序对话框，不改文件关联）
- 目录右键：`用资源管理器打开`、`在资源管理器中显示`、`重新扫描此目录`（离线目录可用来重试连接）、`从列表移除`（只删配置，不动磁盘文件）
- 离线目录的 `用资源管理器打开` / `在资源管理器中显示` 会自动置灰；菜单按视口自动避让，`Esc`、点击别处、滚动或窗口变化都会关闭

**可靠性**

- 状态文件和缩略图缓存先写同目录临时文件、`fsync` 后原子替换，避免崩溃留下半份数据
- `state.json` 每次覆写前保留 `state.json.bak`；损坏文件会保留为 `state.corrupt-<时间>-<序号>.json`
- 扫描返回结构化的成功目录、致命错误、部分读取警告和取消状态；离线目录与无权限错误可区分
- 所有接收路径的自定义命令都在 Rust 侧校验授权根目录，目录添加只接受系统选择器的一次性授权

**灯箱**

- 点击进入大图 / 视频播放，`在文件夹中显示`（仅桌面端）、`原始文件`（调系统默认程序打开）；灯箱内右键同样可调出系统菜单
- 键盘：`↑` `↓` 上一张 / 下一张，`←` `→` 视频快退 / 快进 5 秒，`空格` 播放暂停，`Esc` 关闭
- 全局：`Ctrl+O` 添加目录，`F5` 重新扫描

**网页模式**

同一份 `ui/index.html` 也能直接在浏览器里打开使用：走 `showDirectoryPicker()` 或拖拽文件夹进来，不依赖 Tauri，适合临时快速看图。桌面端会自动切到 Rust 通道，界面代码不需要区分。

---

## 技术栈

| 层 | 选型 |
| --- | --- |
| 壳 | Tauri 2（`protocol-asset` 开启，scope 按添加的目录逐个放行；CSP 为显式策略，阻断外部请求） |
| 后端 | Rust 2021，`walkdir` 遍历、`image` 解码、`kamadak-exif` 方向、`rfd` 目录选择、`base64` 回写封面、`windows-sys`（`SHOpenWithDialog` 等系统调用） |
| 前端 | 原生 HTML + CSS + ES5 风格 JS，单文件，无框架、无构建 |
| 打包 | NSIS 安装包，`lto = "thin"`、`opt-level = "s"`、`strip`、`panic = "abort"` |

---

## 环境要求

- **Windows**（`reveal` / `open_path` 交给 `explorer`，`open_with` 走 `SHOpenWithDialog`，目前仅实现了 Windows 分支）
- Node.js 18+
- Rust 1.92+（`rust-version` 已锁定）
- WebView2 运行时（Win10 1803+ / Win11 一般已内置）

---

## 开发与构建

```bash
npm install          # 只装 @tauri-apps/cli
npm run dev          # tauri dev，热更新窗口
npm run build        # tauri build，产出 NSIS 安装包
```

构建产物在 `src-tauri/target/release/`，安装包在 `src-tauri/target/release/bundle/nsis/`。

如果只想改界面，直接双击 `ui/index.html` 在浏览器里验证即可，不必编译 Rust——但注意浏览器模式下没有缩略图缓存，也没有资源管理器定位、`打开方式` 这些系统能力。

### 质量检查

Rust 侧有 6 个单元测试，覆盖原子替换、路径边界与大小写、路径 key 规范化、选择器一次性授权、损坏状态保留、媒体路径授权：

```bash
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo clippy --locked --manifest-path src-tauri/Cargo.toml -- -D warnings
cargo test --locked --manifest-path src-tauri/Cargo.toml
```

前端没有构建步骤，但改完可以先用 Node 做一次语法检查：

```bash
node -e "const fs=require('fs');const h=fs.readFileSync('ui/index.html','utf8');[...h.matchAll(/<script>([\s\S]*?)<\/script>/g)].forEach(m=>new Function(m[1]));console.log('OK')"
```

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
│   └── src/main.rs               # 全部后端逻辑：扫描 / 缩略图 / 状态 / 系统调用（约 1370 行）
└── ui/
    └── index.html                # 全部界面、样式与逻辑，单文件（约 2180 行）
```

`frontendDist` 直接指向 `../ui`，因此没有前端构建环节，改完刷新即可。

---

## 数据落在哪

| 内容 | 路径 |
| --- | --- |
| 目录库（文件夹列表 + 勾选状态） | `%APPDATA%\com.lumen.gallery\state.json` |
| 状态文件上一版备份 | `%APPDATA%\com.lumen.gallery\state.json.bak` |
| 损坏状态保留 | `%APPDATA%\com.lumen.gallery\state.corrupt-*.json` |
| 缩略图缓存 | `%LOCALAPPDATA%\com.lumen.gallery\cache\thumbs\*.jpg` + 同名 `.json` |
| 崩溃日志 | `%APPDATA%\com.lumen.gallery\panic.log` |

没有内置的「清空缓存」入口：直接删 `thumbs` 目录即可，下次浏览会按需重建。离线或暂时不可访问的目录会继续保留在 `state.json`，不会在加载时被自动剔除。

---

## 后端命令

前端通过 `invoke` 调用，共 14 个：

| 命令 | 作用 |
| --- | --- |
| `pick_folders` | 弹出系统目录选择框（`spawn_blocking`，避免卡 UI）；返回路径同时写入一次性授权 |
| `get_library` / `add_folder` / `add_folders` / `remove_folder` / `set_selection` | 目录库读写，全部立即原子落盘；添加接口只消费选择器授权 |
| `folder_status` | 后台检查目录是否可访问，供侧边栏显示离线状态 |
| `scan_folders` | 批量递归扫描，返回 `{ scans, errors, warnings, cancelled }`；通过 `lumen-scan-progress` 事件推送进度 |
| `cancel_scan` | 给指定 `scanId` 设置取消标记，正在遍历的目录会在下一条文件系统记录处停止 |
| `thumb` | 取图片缩略图，命中缓存直接返回，未命中则生成 |
| `save_thumb` | 接收网页抽出的视频封面（base64 data URL）并原子落盘 |
| `reveal` / `open_path` / `open_with` | 资源管理器定位 / 用系统程序打开 / 原生「打开方式」对话框（`SHOpenWithDialog`，父窗口为主窗口）；只接受授权根目录内路径 |

---

## 已知限制

- **Rust 缩略图只覆盖 `image` crate 已启用的格式**：JPEG、PNG、GIF、WebP、BMP、ICO、TIFF。**HEIC / HEIF / RAW（CR2·NEF·ARW…）/ PSD / AI 会退化为扩展名占位块**，灯箱里也无法预览，只能点「原始文件」或右键「打开方式…」交给系统程序。AVIF / SVG 不生成缩略图，由浏览器直接渲染原文件（大图首次加载会偏慢）；JXL 多数 WebView2 版本不支持解码，会显示占位。
- **视频封面依赖 WebView2 的解码能力**。没有系统解码器（部分 MKV、MOV 变体）时显示「预览不可用」，但文件本身仍可打开。
- **仅 Windows**。移植到 macOS / Linux 需要替换 `reveal`、`open_path` 与 `open_with`（后者依赖 `SHOpenWithDialog`）的实现。
- 单文件 HTML 换取的是零构建成本，代价是 `ui/index.html` 已到 2180 行、`src-tauri/src/main.rs` 已到 1370 行；继续加功能前建议先拆模块。
- 大目录首次扫描仍会将完整元数据一次性通过 IPC 返回，没有分页；已有进度显示和取消，但数十万文件仍会带来明显内存占用。
- Tauri 的 asset scope 不支持运行时撤销单条目录规则：移除目录后，自定义命令已立即拒绝该路径，但原生 asset 访问范围要到重启才完全收缩。
- 只有 Rust 单元测试，没有前端自动化测试与 CI；界面回归目前依赖手工验证。

---

## 版本历史

| 版本 | 主要变化 |
| --- | --- |
| 1.2.2 | 修复右键「打开方式…」不弹窗：改用 `SHOpenWithDialog`，支持中文路径并归属主窗口 |
| 1.2.1 | 新增图片 / 目录右键菜单：资源管理器定位、打开方式、目录重扫与移除 |
| 1.2.0 | 大相册虚拟网格、扫描进度与取消、缓存容量上限、状态与缓存原子写入、路径授权、结构化扫描错误、离线目录保留 |
| 1.1.x | 目录库、缩略图缓存、EXIF 方向、视频抽帧封面、灯箱与基础筛选 |

---

## 许可

仓库暂未附带 LICENSE 文件。
