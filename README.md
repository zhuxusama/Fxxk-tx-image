# PicDiet · 纯 Rust 原生本地 AI 图库瘦身 & 无损硬链接去重工具

> **纯 Rust 原生桌面 GUI（零前后端 · 零端口 · 零浏览器 · 零 WebView）· 单文件 `9.69 MB` · 完整绿色便携压缩包仅 `29.83 MB` · 零 Python / 零 CUDA · N/A/核显/CPU 全通用 · 100% 离线隐私安全**

专为清理 **QQ（`Group2` / `C2C` / NTQQ）、微信、Telegram、Discord 及任意海量杂图文件夹**打造的轻量级开源原生桌面清理工具。

---

### 核心亮点

- **真正纯 Rust 原生桌面应用（`v0.2.0` 彻底告别前后端）**：
  - 基于 `eframe / egui` OpenGL GPU 直接绘制，双击 `picdiet.exe` 直接弹出独立原生窗口（无黑框命令行、不占端口、不弹浏览器、关窗即退）。
  - 支持**系统原生文件夹选择框**、**拖拽文件夹即刻扫描**、**类 Windows 资源管理器 `Ctrl + 滚轮` 缩放卡片（支持一行 2~7 张大图预览）**、**高清原图 / GIF 动图灯箱（滚轮 15%~800% 缩放、拖拽平移、双击放大、`←`/`→` 切图）**、**百万级图库流式低内存三级去重（`--dedup` 独立重跑 / 秒级进度与优雅中断）**、以及**多线程 Win32 NTFS POSIX 极速直删 / 极速清空隔离区（支持跳过隔离区整类直删，全程流式进度零卡死）**。
  - 自动加载系统自带中文字体（微软雅黑 / 苹方 / Noto CJK），零体积增加；同时保留 `--scan` 无头命令行模式供自动化脚本调用。
- **极致轻量，三档按需组合**：
  - **零模型极速版（`0 MB` 模型，仅 `9.69 MB` 单文件）**：开箱即可高速扫描、按体积/格式清理大图、执行三级视觉去重与硬链接合并。
  - **轻量 AI 分类版（默认推荐，仅 `7.11 MB` FP16 GPU / `4.02 MB` INT8 CPU）**：蒸馏自多模态大模型，高置信度分类一致率 **`98.28%`**，DirectML GPU 吞吐 **`900+ 张/秒`**，**纯 CPU 也能跑 `350+ 张/秒`**！
  - **可选中文自由搜图插件（`~130 MB`）**：词表裁剪 + INT8 量化，按需放进 `models/` 即可纯 Rust 离线毫秒级（`19~21 ms`）输入任意中文词（如“二次元动漫”“熊猫头表情包”“聊天记录截图”“二维码”）搜图批量清理。
- **防“熊猫头换字”误伤的三级去重**：
  - `L1 exact`：SHA-256 字节 100% 相同
  - `L2 strict_visual`：视觉同图重压缩（引入 **64×64 RGB 4×4 格子最大局部差异校验**，自动拦截底图相同但配字不同的表情包）
  - `L3 similar_review`：相似图仅人工复核，不自动合并
- **硬链接占位（清理聊天重复图不裂图！）**：
  - 每组自动**保留分辨率与画质最高**的一张，把其余同后缀重复副本替换为指向原图的 **NTFS / APFS / ext4 硬链接**——物理磁盘空间真实释放，聊天软件翻旧记录**完全不裂图**。
- **100% 安全可逆**：
  - 绝不直接永久删除！所有清理和硬链接替换都先把原文件原子移动到同盘隔离区并写 SQLite 回滚日志，随时可在软件内**一键撤销**，确认无误后再打开隔离区彻底清空。

---

### 实测数据（124,258 张 / 61.25 GB 真实 QQ 群图基准）

| 指标 | Python + PyTorch CUDA + SigLIP2 | **PicDiet v0.3.2（纯 Rust 原生 GUI + ONNX）** |
| :--- | :---: | :---: |
| 主程序架构与体积 | `4,283 MB`（Python + PyTorch + CUDA + 浏览器） | **`9.73 MB`** 纯原生单文件 `picdiet.exe`（零端口/零浏览器） |
| 完整绿色便携版（含 DirectML + 双视觉模型） | ~`5,747 MB` | **ZIP `29.83 MB`**（解压 `58.65 MB`） |
| 视觉分类 + 语义向量模型 | `1,464 MB` | **`7.11 MB`**（FP16 GPU）/ **`4.02 MB`**（INT8 CPU） |
| 可选中文自由搜图插件 | 捆绑在内 | **`127.96 MB`** + `2.68 MB` 裁剪词表（Rust 实测 `19~21 ms`/次） |
| 硬件兼容性 | 仅 NVIDIA CUDA | **NVIDIA / AMD / Intel 核显 / 纯 CPU 全通用** |
| 高置信度分类一致率 | 100%（教师基准） | **`98.28%`**（FP16）/ **`94.10%`**（INT8） |
| 纯视觉模型 / 端到端扫描吞吐 | ~188 张/秒（RTX 4070S） | ONNX **`912+` 张/秒**（4070S）/ 笔记本 GTX 1650 Ti 端到端实测 **`540+` 张/秒**（含读盘+解码+入库） |

---

### 快速使用

1. 前往 [Releases](https://github.com/zhuxusama/Fxxk-tx-image/releases) 下载便携压缩包并解压（内含 `picdiet.exe`、`onnxruntime.dll`、`DirectML.dll` 与 `models/student_fp16.onnx`、`student_int8.onnx`）。
2. 双击 `picdiet.exe` 直接启动原生桌面窗口（Windows 若需清理受保护盘符目录，可右键“以管理员身份运行”）。
3. 在 **扫描分析** 页一键点击自动探测到的 QQ / 微信目录，或**直接把任意文件夹拖进窗口**，点击开始扫描。
4. 在 **空间大盘 / 分类 & 大图清理 / 中文 AI 搜图 / 重复图硬链接 / 隔离区 & 撤销** 完成审核与安全清理。

命令行无头扫描 / 独立三级去重（可选，支持 `--min-kb` 跳过小表情极速扫大图）：
```bash
picdiet --scan "D:\Path\To\Images" --batch-size 128 --min-kb 200
picdiet --dedup
```

---

### 从源码编译

```bash
# 需要 Rust 1.88+ 工具链
cargo build --release
```

Linux 编译前需安装系统 GUI 开发库：
```bash
sudo apt-get install -y pkg-config libgtk-3-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libwayland-dev libgl1-mesa-dev
```

Windows 一键打包便携绿色版（含 `picdiet.exe` + DirectML DLL + 7 MB / 4 MB 视觉模型）：
```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build_release.ps1
```

---

### 模型目录说明

将模型放进可执行文件同级的 `models/` 目录即可自动识别（详见 [models/README.md](models/README.md)）：
- `models/student_fp16.onnx`（推荐，7.1 MB）或 `models/student_int8.onnx`（4.0 MB，纯 CPU 优先）
- `models/text_pruned_int8.onnx`（128 MB，可选中文搜图插件）＋ `models/pruned_tokenizer.json`（2.7 MB）

---

### License

[MIT](LICENSE)
