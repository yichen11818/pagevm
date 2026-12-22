<div align="center">

# PageVM

**面向 LLM 的虚拟内存引擎 — 零切块 · 零向量 · 压缩自索引**

*面向代码库、技术文档与规范手册：从比原文还小的 FM-Index 中按需换入完整结构页。*
*专注可验证的 Agent 内存（零切块、零向量）；若需口语/同义词单跳召回，请保留或配合 Embedding 混合使用。*

[![CI](https://github.com/yichen11818/pagevm/actions/workflows/ci.yml/badge.svg)](https://github.com/yichen11818/pagevm/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/yichen11818/pagevm?color=34d399)](https://github.com/yichen11818/pagevm/releases/latest)
[![crates.io](https://img.shields.io/crates/v/pagevm?color=f97316)](https://crates.io/crates/pagevm)
[![PyPI](https://img.shields.io/pypi/v/pagevm?color=3b82f6)](https://pypi.org/project/pagevm/)
[![License: MIT](https://img.shields.io/badge/License-MIT-34d399.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-单二进制%20(~7.5%20MiB)-38bdf8.svg)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-17%20个原生工具-fbbf24.svg)](#一键接入-mcp-server)
[![Glama MCP](https://glama.ai/mcp/servers/@yichen11818/pagevm/badges/score.svg)](https://glama.ai/mcp/servers/@yichen11818/pagevm)
[![M8ven Score](https://m8ven.ai/badge/mcp/yichen11818-pagevm-v44w4a?v=91278d7a93e54ad1cd9a9690ab6910b2)](https://m8ven.ai/mcp/yichen11818-pagevm-v44w4a?s=readme)
[![Indexed on TensorBlock MCP Index](https://mcp-index.tensorblock.co/v1/servers/github-yichen11818-pagevm-a9dff878/badge.svg)](https://www.tensorblock.co/mcp/servers/github-yichen11818-pagevm-a9dff878)

<a href="https://origintech.live/products/pagevm" target="_blank"><img src="https://origintech.live/badge.svg" alt="PageVM — featured on Origin Tech" width="200" height="44"></a>

[English](README.md) | **简体中文** | [官网](https://yichen11818.github.io/pagevm/)

<br/>

<img src="docs/assets/demo.gif" alt="PageVM 实测终端演示：索引 3,276 个文件压到 38.6%、删除源文件、微秒级中英文检索、校验逐字引文、100% SHA-256 无损还原" width="100%" />

<sub>基于 <code>hello-algo</code>（3,276 文件 / 8.44 MiB）的真实 <code>pagevm v0.2.0</code> 输出：压至 <b>3.26 MiB（原文 38.6%）</b>、删掉全部源文件后仍可微秒级精确与无分词中文检索，并 <b>3,276/3,276 SHA-256</b> 逐字节无损还原。</sub>

</div>

**一行安装预编译单二进制**（无需安装 Rust，自动校验 SHA-256）：

```bash
# Homebrew（macOS Apple Silicon / Intel & Linux x86_64）
brew install yichen11818/tap/pagevm

# Cargo（crates.io，加 `--features tree-sitter` 可开启可选 AST 与调用图解析）
cargo install pagevm

# Python SDK（PyPI，零外部依赖）
pip install pagevm

# macOS / Linux 一键安装脚本
curl -fsSL https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.sh | sh
```

```powershell
# Windows (x86_64 PowerShell)
irm https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.ps1 | iex
```

```bash
# 官方 GHCR Docker 镜像（非 root stdio MCP Server）
docker run -i --rm -v "$PWD:/data:ro" -v pagevm-store:/store ghcr.io/yichen11818/pagevm
```

---

## 为什么做 PageVM？

传统 RAG 试图给 LLM 外挂长期记忆，但三个核心环节都是结构性妥协：

1. **暴力裁切（Chunking）破坏语义**：按固定 token 硬切会打断标题层级、表格、跨段指代与代码作用域，随后再用 overlap、父子块等补丁勉强粘合。
2. **Embedding 有损且极度膨胀**：把代码符号、报错码（如 `ERR_REFRESH_REUSE_4019`）、否定逻辑、版本号和精确数字压成浮点向量会丢掉关键信息，同时让磁盘占用膨胀 **10×–30×**。
3. **开环一次召回、缺乏内存回收**：检索结果不断往 Prompt 里堆砌，既不追踪“哪些证据已证实、哪些缺口未解决”，也不会校验模型引用的原文到底是不是编造的。

**PageVM 借鉴操作系统虚拟内存，把 4 篇前沿论文融合成一个纯 Rust 单二进制引擎：**

- **压缩 FM-Index 自索引（磁盘交换区）**：纯 Rust 线性时间 `SA-IS` 后缀数组 + BWT + 顶向下并行 Huffman 形状小波树（2048-bit 双向运行时 SIMD `AVX2`/`POPCNT`/`NEON` & SWAR `CompactBitVec`）+ 位压缩采样 `SA/ISA` + 64 文档分块按需懒加载页表（`PVM1` v5，8 字节对齐支持零拷贝 `--mmap`，28 MiB 仓库完整打开仅 **`2.76 ms`**，向下兼容 v3/v4）。**磁盘上不存第二份原文**，`.pvm` 总体积低至**原文的 38.6–45.7%**（`v5` `39.2–42.0%`，FM-Index 核心低至 **34.4%**），却支持 **100% SHA-256 无损字节还原**（`pagevm export`）与 **`O(|pattern|)` 微秒级精确子串统计**。
- **原生结构页表（MMU）**：毫秒级解析 Markdown 标题树（兼容 YAML Frontmatter、防代码块伪标题）、源码符号（Rust / Python / TS / JS 含箭头函数 / Go / Java / C / C++ / C#）、JSON、SQL DDL、TOML / YAML / HTML 及跨文档双向引用 — **入库零 LLM API 调用**；如需更深层的 AST 嵌套方法与跨文件调用图，可按需开启 `cargo build --release --features tree-sitter`（默认编译保持 100% 零 C 工具链）。
- **工作内存分页器与上下文 GC（RAM）**：按严格的 Token 预算挂载完整结构页（`doc.md#p4`），支持 `pin` 与自动 LRU 换出；内置 **MemR³ 证据缺口状态机**（`retrieve → page_in → record_evidence → evict → answer`），消化完毕的页面立刻被掩码为单行 stub 释放显存/上下文，同时保留已验证的证据 ID。
- **FM-Index 逐字引用校验**：每条证据引文自动通过 FM-Index 反向搜索验证，**杜绝幻觉引用**。
- **可编程 RLM 运行时**：支持安全沙箱查询脚本（`pagevm eval`）与递归 `sub_query()` 子模型分治。
- **Sleep-Time 离线整理（`VACUUM`）**：空闲期直接从压缩 BWT 合并 LSM 增量段（即使原始源文件已删除也能重建）、基于 **Kasai LCP 发现跨文档精确重复块（零向量）**、识别 `supersedes` / `deprecated` / 标题冲突、导出 **Obsidian 兼容的 Living Wiki**，并可选生成单句 LLM 页面摘要缓存。

<p align="center">
  <img src="docs/assets/architecture.svg" alt="PageVM Architecture" width="100%" />
</p>

---

## 实测基准（真实开源仓库）

以下数据均由 `pagevm bench` 在同一台机器实测得出（Windows 11，AMD Ryzen 7 7800X3D，`v0.3.0` 单二进制 `6.64 MiB`，`PVM1` v3，`std::thread::scope` 多核建库、单线程查询，**0 次 LLM 调用，0 个 Embedding 模型**）：

| 真实语料库 | 文件数 | 结构页数 | 原始体积 | `.pvm` 总大小（含页表） | FM-Index 核心 | 建库耗时 | 冷加载 | 无损校验 (SHA-256) | `count()` p50 | `search_pages()` p50 | 线性扫描 p50 | **加速比** |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: | ---: | ---: | ---: | ---: |
| `pagevm` 自身 (`SA/32`) | 54 | 557 | 582.6 KiB | **358.7 KiB (61.6%)** | 334.2 KiB (57.4%) | **46 ms** (12.5 MiB/s) | 1.4 ms | 54 / 54 | **2.2 µs** | **277.6 µs** | 181.7 µs | **82.6×** |
| `hello-algo` (`SA/32` 默认) | 3,276 | 9,140 | 8.44 MiB | **3.86 MiB (45.7%)** | 3.50 MiB (41.4%) | **1.09 s** (7.74 MiB/s) | 10.4 ms | 3,276 / 3,276 | **3.3 µs** | **456.6 µs** | 2,481.5 µs | **752.0×** |
| `hello-algo` (`SA/64`, `ISA/128`) | 3,276 | 9,140 | 8.44 MiB | **3.26 MiB (38.6%)** | **2.90 MiB (34.4%)** | **1.14 s** (7.39 MiB/s) | 12.1 ms | 3,276 / 3,276 | **3.4 µs** | **507.1 µs** | 2,471.4 µs | **726.9×** |
| `new-api` (`SA/64`, 单段) | 2,802 | 23,824 | 28.05 MiB | **11.72 MiB (41.8%)** | **10.78 MiB (38.4%)** | **3.67 s** (7.65 MiB/s) | 27.9 ms | **2,802 / 2,802** | **5.2 µs** | **1,031.0 µs** | 10,440.7 µs | **2,007.8×** |
| `new-api` (`SA/64`, 8 分片*) | 2,802 | 23,824 | 28.05 MiB | **12.20 MiB (43.5%)** | 11.26 MiB (40.1%) | **0.81 s (34.5 MiB/s)** | **9.0 ms** | **2,802 / 2,802** | 47.9 µs | 1,454.0 µs | 10,586.8 µs | 221.0× |

> *\*开启 `--max-segment-mb 4` 后自动分片并行构建 `SA-IS`（**0.89 s / 31.6 MiB/s**，加 `--no-dupes` 可达 **0.72 s / 38.8 MiB/s**），并行冷加载仅 **8.4 ms**；空闲时执行 `pagevm sleep` 即可合并回单段恢复个位数微秒 `count()`。*
> 当语料体积增长 **57 倍**（`502 KiB → 28.05 MiB`）时，线性扫描耗时暴涨 **69 倍**（`150 µs → 10,302 µs`），而单段 FM-Index `count()` 始终停留在**个位数微秒（`2.0 µs → 5.9 µs`）**。

### 横向实测：vs SQLite FTS5 & `ripgrep`（完全相同的文件集）

可通过 `python scripts/bench_compare.py <目录>` 复现（每类 20 条真实查询：整词标识符 / 词内任意中段子串 / 无分词 3 字中文；SQLite `3.50.4`，PageVM `SA/64 ISA/128`）：

| 语料库 | 自包含引擎 | 总磁盘占用 | 占原文比 | 建库耗时 | 内存热查 `p50` | 整词 | 任意中段子串 | 无分词中文 |
| :--- | :--- | ---: | ---: | ---: | ---: | :---: | :---: | :---: |
| `hello-algo` (`8.44 MiB`) | **PageVM `.pvm`（单段）** | **3.26 MiB** | **38.6%** | 1.20 s *(分片 0.52 s)* | **3.4 µs** | **20/20** | **20/20** | **20/20** |
| `hello-algo` (`8.44 MiB`) | SQLite FTS5 (`unicode61`) | 16.15 MiB | 191.3% (5.0×) | **0.19 s** | 171.8 µs | 18/20 | 0/20 | 1/20 |
| `hello-algo` (`8.44 MiB`) | SQLite FTS5 (`trigram`) | 35.14 MiB | 416.3% (**10.8×**) | 1.14 s | 240.1 µs (**70×**) | 20/20 | 20/20 | 20/20 |
| `hello-algo` (`8.44 MiB`) | `ripgrep` (`rg -F -c`) | 8.44 MiB | 100.0% (2.6×) | **0 s** | *168.5 ms CLI* | exact | exact | exact |
| `new-api` (`28.05 MiB`) | **PageVM `.pvm`（单段）** | **11.72 MiB** | **41.8%** | 3.44 s *(分片 0.85 s)* | **5.5 µs** | **20/20** | **20/20** | **20/20** |
| `new-api` (`28.05 MiB`) | SQLite FTS5 (`unicode61`) | 42.75 MiB | 152.4% (3.6×) | **0.61 s** | 206.8 µs | 7/20 | 0/20 | 1/20 |
| `new-api` (`28.05 MiB`) | SQLite FTS5 (`trigram`) | 98.25 MiB | 350.2% (**8.4×**) | 4.00 s | 675.7 µs (**123×**) | 20/20 | 20/20 | 20/20 |
| `new-api` (`28.05 MiB`) | `ripgrep` (`rg -F -c`) | 28.05 MiB | 100.0% (2.4×) | **0 s** | *180.8 ms CLI* | exact | exact | exact |

<sub>完整说明见 <a href="docs/BENCHMARKS.md">docs/BENCHMARKS.md</a>（含 <code>v0.4.0</code> <code>--mmap</code> 零拷贝打开 <code>0.35–0.67 ms</code>、单次 CLI <code>count</code> 降 <code>44.5%</code>、SIMD 实测说明与 8 阶段 Profiler）。</sub>

### 结构完整性与引文校验：vs 固定切块 RAG

可通过 `python scripts/bench_rag_eval.py <目录> --queries 30` 零 API Key 复现（直接通过 `pagevm --mmap mcp` 常驻服务对比 SQLite FTS5 重叠切块基线）：

| 语料库 | 引擎 / 切块方式 | 磁盘（占原文） | 整词 / 中段 / 中文@5 | **完整代码块保留** | **命中含截断 `` ``` ``** | 库内断块总数 |
| :--- | :--- | ---: | :---: | :---: | :---: | ---: |
| `hello-algo` (`8.44 MiB`) | **PageVM 完整结构页 (`.pvm` v4)** | **3.26 MiB (38.6%)** | **100% / 100% / 100%** | **26/30 (87%)** | **0/30 (0%)** | **0（零切块）** |
| `hello-algo` (`8.44 MiB`) | FTS5 `unicode61` (`512-tok`, 256B 重叠) | 20.46 MiB (242.4%) | 97% / 7% / 23% | 20/27 (74%) | 23/27 (**85%**) | 205 / 5,482 |
| `hello-algo` (`8.44 MiB`) | FTS5 `trigram` (`512-tok`, 256B 重叠) | 43.39 MiB (514.0%) | 100% / 100% / 100% | 18/26 (69%) | 22/26 (**85%**) | 205 / 5,482 |
| `hello-algo` (`8.44 MiB`) | FTS5 `trigram` (`128-tok`, 64B 重叠) | 46.30 MiB (548.5%) | 100% / 100% / 100% | 2/19 (11%) | 7/19 (37%) | 397 / 18,144 |
| `new-api` (`28.05 MiB`) | **PageVM 完整结构页 (`.pvm` v4)** | **11.72 MiB (41.8%)** | **100% / 100% / 100%** | **6/6 (100%)** | **0/6 (0%)** | **0（零切块）** |
| `new-api` (`28.05 MiB`) | FTS5 `trigram` (`512-tok`, 256B 重叠) | 158.30 MiB (**564.2%**) | 100% / 100% / 100% | 5/7 (71%) | 1/7 (14%) | 31 / 16,897 |

<sub>逐字引文校验（<code>vm_verify_quote</code>）：两库真实引文 <b>30/30 (100%)</b> 通过，篡改/幻觉引文误报 <b>0/30 (0%)</b>；MemR³ 上下文 GC 分别避免整文加载 <b>80,545 / 54,000</b> tokens 并回收 <b>30,969 / 8,683</b> tokens。权衡：完整结构页单次挂载均值为 <code>1,480–2,085</code> tokens（固定切块为 <code>155–672</code>），建议配合 <code>vm_read_lines</code> 与 <code>vm_evict</code> 控制上下文预算。完整说明见 <a href="docs/BENCHMARKS.md">docs/BENCHMARKS.md</a>。</sub>

---

## 适用场景与不适用场景（vs `ripgrep` / 向量 RAG）

- **最适合用 PageVM 的场景**：
  - **中大型结构化文档、代码库、RFC、合同/合规规范与手册（约 `1 MiB – 2 GiB/段`）**：要求标题层级、代码块、表格和上下文绝不被暴力切块截断。
  - **MCP / Coding / 研究型 Agent**：需要按 Token 预算挂载与淘汰页面（`vm_page_in` / `vm_evict`）、微秒级精确符号/报错码/无分词中文检索，以及逐字防幻觉引文校验（`vm_verify_quote`）。
  - **离线 / 端侧 / 容器知识包分发**：将文档（含 `--extract-docs` 提取的 `.docx`/`.pdf`）打包为仅为原文 **39–46%** 的单 `.pvm` 自包含文件，零向量库、零 Embedding 模型、零外部服务。
- **不要拿 PageVM 直接替代的场景**：
  - **单跳口语/同义改写/潜台词召回**（如玩家/NPC 对话记忆、客服 FAQ 等不带原词的模糊意图查询）：请保留稠密向量（如 ONNX / 向量检索），或采用 **Hybrid 混合检索（RRF）**——向量路负责口语语义泛化，PageVM 负责精确规则/专有名词与原文验真。
  - **极小、无结构、高频写入的碎片文本**（如逐轮聊天记录、`< 50 KiB` 零散笔记）：缺少章节树结构，且高频单条追加更适合 SQLite 或内存索引，而非面向读多写少的 LSM FM-Index 段。
  - **本地小型活代码目录的随手单次搜索**：直接用 `ripgrep`（零索引构建成本，直接扫活文件）。
  - **多机分布式 TB 级集群或多模态（图/音/视频）检索**：请使用专用分布式搜索或向量数据库。

---

## 论文来源

详细设计映射见 [docs/PAPERS.md](docs/PAPERS.md)：

- **Infini-gram mini** ([arXiv:2506.12229](https://arxiv.org/abs/2506.12229)) — 压缩 FM-Index 自索引，`O(|pattern|)` 精确子串与续写分布查询。
- **MemR³** ([arXiv:2512.20237](https://arxiv.org/abs/2512.20237)) — 显式证据缺口状态机与已读页面掩码 GC。
- **Recursive Language Models** ([arXiv:2512.24601](https://arxiv.org/abs/2512.24601)) — 将超长语料视为可编程外部内存环境并支持递归 `sub_query()` 分治。
- **Sleep-time Compute** ([arXiv:2504.13171](https://arxiv.org/abs/2504.13171)) — 利用空闲期离线压缩、发现冲突/重复、编译活维基与预生成摘要。

---

## 30 秒快速上手

也可直接从 [GitHub Releases](https://github.com/yichen11818/pagevm/releases/latest) 下载预编译包，或从源码编译：

```bash
git clone https://github.com/yichen11818/pagevm.git
cd pagevm
cargo install --path .

# 1. 建库（零 LLM 调用，多核并行，自动遵守 .gitignore）
pagevm index ./examples/sample_kb
# 大型仓库可开启多核分片 SA-IS 加速（最高 ~39 MiB/s；后续可用 `pagevm sleep` 合并回单段）：
# pagevm index /path/to/large-repo --sa-rate 64 --isa-rate 128 --max-segment-mb 4 --no-dupes

# 2. 查看压缩率与 FM-Index 字节构成
pagevm stat

# 3. 浏览零切块原生结构页表
pagevm tree

# 4. 零向量结构页排序 & 中英文精确/正则/续写检索（支持 `--mmap` 零拷贝映射与 `--verify` 校验）
pagevm --mmap count "ERR_RATE_LIMIT_4291"
pagevm search "Ed25519 access token TTL"
pagevm search "15 分钟" --exact
pagevm search "ERR_[A-Z_]+_[0-9]+" --regex
pagevm search "ERR_" --next

# 5. 直接从压缩 BWT 无损还原单页，或一键恢复整个知识库并校验 SHA-256
pagevm read "rfc_002_auth_v2.md#p4"
pagevm export ./restored_kb

# 6. 校验逐字引文（防幻觉）
pagevm verify "15 minutes"

# 7. 运行 Sleep-time 离线压缩、LCP 重复检测、版本冲突识别 & 导出 Living Wiki
pagevm sleep --min-dupe-len 100
pagevm dupes

# 8. 离线证据包（无需 API Key）或接入任意 OpenAI 兼容模型（DeepSeek/Gemini/Ollama/vLLM）
pagevm ask "令牌过期时间从 v1 到 v2 有什么变化？" --no-llm
# OPENAI_API_KEY="sk-..." pagevm ask "对比 auth v1 和 v2 的令牌有效期与错误码"

# 9. 启动内置单色 Web Inspector 与 REST API（加 `--watch .` 自动监听文件变更增量热更新）
pagevm serve --port 7420 --watch .
```

---

## 内置 Web Inspector（`pagevm serve`）

零 Node/npm 依赖的单二进制单色技术控制台：`search`（`/` 聚焦）、`tree`、`eval`、`dupes`、`view`、`working memory` 分页器与会话 Token 节省统计。

<p align="center">
  <img src="docs/assets/web-inspector.png" alt="PageVM 单色 Web Inspector 界面截图" width="100%" />
</p>

---

## 一键接入 MCP Server

内置 **17 个原生 MCP 工具**（`vm_stat`、`vm_tree`、`vm_count`、`vm_locate`、`vm_search_pages`、`vm_regex`、`vm_page_in`、`vm_read_lines`、`vm_evict`、`vm_record_evidence`、`vm_verify_quote`、`vm_add_gap`、`vm_resolve_gap`、`vm_state`、`vm_links`、`vm_dupes`、`vm_next`），加上 `--watch` 即可在全新仓库免预建库启动并自动增量同步。

**一行命令自动写入配置**（自动安全合并已有 JSON 并生成 `.bak` 备份；支持 `claude-code`、`cursor`、`vscode`、`claude-desktop`、`windsurf`、`antigravity`、`generic`）：

```bash
pagevm setup claude-code --dry-run   # 先预览合并结果
pagevm setup claude-code             # 写入 .mcp.json（默认开启 --mmap --watch .）
pagevm setup cursor                  # 写入 .cursor/mcp.json
pagevm setup vscode                  # 写入 .vscode/mcp.json
pagevm doctor                        # 检查 SIMD 内核、PVM1 版本、mmap 状态与 MCP 配置
```

也可手动配置：

```json
{
  "mcpServers": {
    "pagevm": {
      "command": "pagevm",
      "args": ["--store", "/你的项目路径/.pagevm", "mcp", "--watch", "/你的项目路径", "--budget", "16384"]
    }
  }
}
```

Python 零依赖 SDK 用法见 [`python/README.md`](python/README.md) 与 [`examples/python_rlm_demo.py`](examples/python_rlm_demo.py)。PageVM 已收录于 [Glama MCP 目录](https://glama.ai/mcp/servers/@yichen11818/pagevm)，可直接浏览 17 个工具定义或使用 [MCP Inspector](https://glama.ai/mcp/inspector) 调试。

---

## 坦诚的边界与局限

- **纯同义改写与口语潜台词（无共享字面词）**：单次字面检索不会自动把“汽车”匹配到“轿车”，也不会直接召回不含原词的口语潜台词。建议配合 `pagevm ask` 或 MCP Agent 浏览 `vm_tree` 目录并换词多轮追问；若是单跳低延迟语义场景，请与 Embedding 组成 Hybrid 混合检索。
- **整页挂载的单次 Token 体积偏大**：为保证代码块与章节完整，完整页单次挂载均值约为 `1,480–2,085` tokens（固定切块为 `155–672`）。遇到超长章节时请结合 `vm_read_lines` 按行读取并用 `vm_evict` 及时回收上下文预算。
- **读多写少、单机边界与极小语料**：Huffman 小波树与 `C[]` 前缀表存在约 10 KiB 固定头部开销，`< ~50 KiB` 时 `.pvm` 会大于原文（数百 KiB / MiB 以上稳定在 **~39–46%**）；LSM 段适合读多写少的文档库而非高频单条追加。当前单段采用 `u32` 坐标（单段上限约 `2 GiB`，多段可扩展），不含多机分布式 TB 级集群与多模态检索。
- **DOCX / PDF 文档**：`pagevm index --extract-docs` 已内置纯 Rust `.docx` 标题/列表/表格提取（零新依赖，存为 `<file>.docx.md`），若系统装有 `pdftotext` 亦自动提取 `.pdf` 文本；扫描版/复杂排版 PDF 仍建议先用 `marker` / `docling` 转为 Markdown。

## 社区与致谢

- [GitHub Discussions](https://github.com/yichen11818/pagevm/discussions) / [Issues](https://github.com/yichen11818/pagevm/issues)
- [LINUX DO](https://linux.do) — 社区交流与反馈

## 开源协议

MIT © 2026 [yichen11818](https://github.com/yichen11818)
