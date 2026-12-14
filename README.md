# PicDiet · 极轻本地 AI 图库瘦身 & 无损硬链接去重工具

> **单个原生可执行文件（`7.05 MB`）· 绿色便携压缩包仅 `28.46 MB` · 零 Python · 零 CUDA 依赖 · N/A/核显通用 GPU 加速 · 100% 离线隐私安全**

专为清理 **QQ（`Group2` / `C2C` / NTQQ）、微信、Telegram、Discord 及任意海量杂图文件夹**打造的轻量级开源清理工具。

---

### 核心亮点

- **极致轻量，下载即跑**：纯 Rust 原生后端 + 编译内嵌单文件 Web 控制台，告别 4+ GB PyTorch/CUDA 环境。
  - **纯清理/去重模式（`0 MB` 模型）**：开箱即可高速扫描、按体积/格式清理大图、执行三级视觉去重与硬链接合并。
  - **内置超小 AI 分类模型（仅 `7.1 MB` FP16 / `4.0 MB` INT8）**：蒸馏自多模态大模型，高置信度分类一致率 **`98.28%`**，DirectML GPU 吞吐 **`900+ 张/秒`**，**纯 CPU 也能跑 `350+ 张/秒`**！
  - **可选中文自由搜图插件（`~130 MB`）**：词表裁剪 + INT8 量化，按需放进 `models/` 即可离线毫秒级输入任意中文词（如“二次元动漫”“熊猫头表情包”“聊天记录截图”“二维码”）搜图批量清理。
- **防“熊猫头换字”误伤的三级去重**：
  - `L1 exact`：SHA-256 字节 100% 相同
  - `L2 strict_visual`：视觉同图重压缩（引入 **64×64 RGB 4×4 格子最大局部差异校验**，自动拦截底图相同但配字不同的表情包）
  - `L3 similar_review`：相似图仅人工复核，不自动合并
- **硬链接占位（清理聊天重复图不裂图！）**：
  - 每组自动**保留分辨率与画质最高**的一张，把其余同后缀重复副本替换为指向原图的 **NTFS / APFS / ext4 硬链接**——物理磁盘空间真实释放，聊天软件翻旧记录**完全不裂图**。
- **100% 安全可逆**：
  - 绝不直接永久删除！所有清理和硬链接替换都先把原文件原子移动到同盘隔离区并写 SQLite 回滚日志，随时可在网页**一键撤销**，确认无误后再彻底清空释放空间。

---

### 实测数据（124,258 张 / 61.25 GB 真实 QQ 群图基准）

| 指标 | Python + PyTorch CUDA + SigLIP2 | **PicDiet（Rust + ONNX DirectML）** |
| :--- | :---: | :---: |
| 主程序体积 | 4,283 MB（Python + PyTorch + CUDA 环境） | **`7.05 MB`** 单文件 `picdiet.exe` |
| 完整绿色版（含 DirectML + 双视觉模型） | ~5,747 MB | **ZIP `28.46 MB`**（解压 `56.02 MB`） |
| 视觉分类 + 语义向量模型 | 1,464 MB | **`7.11 MB`**（FP16 GPU）/ **`4.02 MB`**（INT8 CPU） |
| 可选中文自由搜图插件 | 捆绑在内 | **`127.96 MB`** + `2.68 MB` 裁剪词表（Rust 实测 `19~21 ms`/次） |
| 硬件兼容性 | 仅 NVIDIA CUDA | **NVIDIA / AMD / Intel 核显 / 纯 CPU 全通用** |
| 高置信度分类一致率 | 100%（教师基准） | **`98.28%`**（FP16）/ **`94.10%`**（INT8） |
| 纯视觉模型吞吐（ONNX） | ~188 张/秒（RTX 4070S） | **`912~926` 张/秒**（DirectML）/ **`348~373` 张/秒**（纯 CPU） |

---

### 快速使用

1. 前往 [Releases](https://github.com/zhuxusama/Fxxk-tx-image/releases) 下载便携压缩包并解压（内含 `picdiet.exe`、`onnxruntime.dll`、`DirectML.dll` 与 `models/student_fp16.onnx`）。
2. 双击 `picdiet.exe`（Windows 若需清理受保护盘符目录，可右键“以管理员身份运行”），浏览器会自动打开 `http://127.0.0.1:8765`。
3. 在 **⚡ 扫描分析** 页选择自动探测到的 QQ/微信目录（或粘贴任意文件夹），点击开始扫描。
4. 在 **空间大盘 / 分类与大图清理 / 中文搜图 / 重复图硬链接合并** 完成审核与安全清理。

---

### 从源码编译

```bash
# 需要 Rust 1.88+ 工具链
cargo build --release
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
