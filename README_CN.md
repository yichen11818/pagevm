<div align="center">

# PageVM

**面向 LLM 的虚拟内存引擎 — 零切块 · 零向量 · 压缩自索引**

*别再把完整的文档撕成 512-token 碎片、压成有损又臃肿的向量了。*
*像操作系统管理虚拟内存一样，从比原文还小的 FM-Index 中按需换入完整结构页。*

[![CI](https://github.com/yichen11818/pagevm/actions/workflows/ci.yml/badge.svg)](https://github.com/yichen11818/pagevm/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-34d399.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-单二进制%20(~6.3%20MiB)-38bdf8.svg)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-17%20个原生工具-fbbf24.svg)](#一键接入-mcp-server)

[English](README.md) | **简体中文**

</div>

---

## 为什么做 PageVM？

传统 RAG 试图给 LLM 外挂长期记忆，但三个核心环节都是结构性妥协：

1. **暴力裁切（Chunking）破坏语义**：按固定 token 硬切会打断标题层级、表格、跨段指代与代码作用域，随后再用 overlap、父子块等补丁勉强粘合。
2. **Embedding 有损且极度膨胀**：把代码符号、报错码（如 `ERR_REFRESH_REUSE_4019`）、否定逻辑、版本号和精确数字压成浮点向量会丢掉关键信息，同时让磁盘占用膨胀 **10×–30×**。
3. **开环一次召回、缺乏内存回收**：检索结果不断往 Prompt 里堆砌，既不追踪“哪些证据已证实、哪些缺口未解决”，也不会校验模型引用的原文到底是不是编造的。

**PageVM 借鉴操作系统虚拟内存，把 4 篇前沿论文融合成一个纯 Rust 单二进制引擎：**

- **压缩 FM-Index 自索引（磁盘交换区）**：纯 Rust 线性时间 `SA-IS` 后缀数组 + BWT + Huffman 形状小波树（2048-bit 缓存行对齐双向 SWAR `POPCNT` `CompactBitVec`）+ 位压缩采样 `SA/ISA`。**磁盘上不存第二份原文**，`.pvm` 文件只有**原文体积的 ~40–48%**（FM-Index 核心低至 **34.4%**），却支持 **100% SHA-256 无损字节还原**（`pagevm export`）与 **`O(|pattern|)` 微秒级精确子串统计**。
- **原生结构页表（MMU）**：毫秒级解析 Markdown 标题树（兼容 YAML Frontmatter、防代码块伪标题）、源码符号（Rust / Python / TS / JS 含箭头函数 / Go / Java / C / C++ / C#）、JSON、SQL DDL、TOML / YAML / HTML 及跨文档双向引用 — **入库零 LLM API 调用**。
- **工作内存分页器与上下文 GC（RAM）**：按严格的 Token 预算挂载完整结构页（`doc.md#p4`），支持 `pin` 与自动 LRU 换出；内置 **MemR³ 证据缺口状态机**（`retrieve → page_in → record_evidence → evict → answer`），消化完毕的页面立刻被掩码为单行 stub 释放显存/上下文，同时保留已验证的证据 ID。
- **FM-Index 逐字引用校验**：每条证据引文自动通过 FM-Index 反向搜索验证，**杜绝幻觉引用**。
- **可编程 RLM 运行时**：支持安全沙箱查询脚本（`pagevm eval`）与递归 `sub_query()` 子模型分治。
- **Sleep-Time 离线整理（`VACUUM`）**：空闲期直接从压缩 BWT 合并 LSM 增量段（即使原始源文件已删除也能重建）、基于 **Kasai LCP 发现跨文档精确重复块（零向量）**、识别 `supersedes` / `deprecated` / 标题冲突、导出 **Obsidian 兼容的 Living Wiki**，并可选生成单句 LLM 页面摘要缓存。

<p align="center">
  <img src="docs/assets/architecture.svg" alt="PageVM Architecture" width="100%" />
</p>

---

## 实测基准（真实开源仓库）

以下数据均由 `pagevm bench` 在同一台机器实测得出（Windows 11，AMD Ryzen 7 7800X3D，单二进制 `6.27 MiB`，`PVM1` v2，**0 次 LLM 调用，0 个 Embedding 模型**）：

| 真实语料库 | 文件数 | 结构页数 | 原始体积 | `.pvm` 总大小（含页表） | FM-Index 核心 | 建库耗时 | 无损校验 (SHA-256) | `count()` p50 | `raw_locate(10)` p50 | `Store locate(10)` p50 | 线性扫描 p50 | **加速比** |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | :---: | ---: | ---: | ---: | ---: | ---: |
| `pagevm` 自身 (`SA/32`) | 50 | 464 | 448.1 KiB | **287.9 KiB (64.2%)** | 256.8 KiB (57.3%) | 75 ms | 50 / 50 | **2.0 µs** | 20.7 µs | 236.3 µs | 138.2 µs | **69.1×** |
| `hello-algo` (`SA/32` 默认) | 3,276 | 9,140 | 8.44 MiB | **4.04 MiB (47.9%)** | 3.50 MiB (41.4%) | 3.71 s | 3,276 / 3,276 | **4.1 µs** | **32.8 µs** | 383.6 µs | 2,846.0 µs | **694.1×** |
| `hello-algo` (`SA/64`, `ISA/128`) | 3,276 | 9,140 | 8.44 MiB | **3.45 MiB (40.8%)** | **2.90 MiB (34.4%)** | 3.56 s | 3,276 / 3,276 | **4.0 µs** | 62.1 µs | 408.9 µs | 2,750.3 µs | **687.6×** |
| `new-api` (`SA/64`, `ISA/128`) | 2,802 | 23,824 | 28.05 MiB | **12.28 MiB (43.8%)** | **10.78 MiB (38.4%)** | **6.45 s** | **2,802 / 2,802** | **6.6 µs** | **209.5 µs** | 1,179.7 µs | 11,756.0 µs | **1,781.2×** |

> 当语料体积增长 **64 倍**（`448 KiB → 28.05 MiB`）时，线性扫描耗时暴涨 **85 倍**（`138 µs → 11,756 µs`），而 PageVM 的 FM-Index `count()` 始终停留在**个位数微秒（`2.0 µs → 6.6 µs`）**。详见 [docs/BENCHMARKS.md](docs/BENCHMARKS.md)。

---

## 论文来源

详细设计映射见 [docs/PAPERS.md](docs/PAPERS.md)：

- **Infini-gram mini** ([arXiv:2506.12229](https://arxiv.org/abs/2506.12229)) — 压缩 FM-Index 自索引，`O(|pattern|)` 精确子串与续写分布查询。
- **MemR³** ([arXiv:2512.20237](https://arxiv.org/abs/2512.20237)) — 显式证据缺口状态机与已读页面掩码 GC。
- **Recursive Language Models** ([arXiv:2512.24601](https://arxiv.org/abs/2512.24601)) — 将超长语料视为可编程外部内存环境并支持递归 `sub_query()` 分治。
- **Sleep-time Compute** ([arXiv:2504.13171](https://arxiv.org/abs/2504.13171)) — 利用空闲期离线压缩、发现冲突/重复、编译活维基与预生成摘要。

---

## 30 秒快速上手

```bash
git clone https://github.com/yichen11818/pagevm.git
cd pagevm
cargo build --release

# 1. 建库（零 LLM 调用，自动遵守 .gitignore）
./target/release/pagevm index ./examples/sample_kb

# 2. 查看压缩率与 FM-Index 字节构成
./target/release/pagevm stat

# 3. 浏览零切块原生结构页表
./target/release/pagevm tree

# 4. 零向量结构页排序 & 中英文精确/正则/续写检索
./target/release/pagevm search "Ed25519 access token TTL"
./target/release/pagevm search "15 分钟" --exact
./target/release/pagevm search "ERR_[A-Z_]+_[0-9]+" --regex
./target/release/pagevm search "ERR_" --next

# 5. 直接从压缩 BWT 无损还原单页，或一键恢复整个知识库并校验 SHA-256
./target/release/pagevm read "rfc_002_auth_v2.md#p4"
./target/release/pagevm export ./restored_kb

# 6. 校验逐字引文（防幻觉）
./target/release/pagevm verify "15 minutes"

# 7. 运行 Sleep-time 离线压缩、LCP 重复检测、版本冲突识别 & 导出 Living Wiki
./target/release/pagevm sleep --min-dupe-len 100
./target/release/pagevm dupes

# 8. 离线证据包（无需 API Key）或接入任意 OpenAI 兼容模型（DeepSeek/Gemini/Ollama/vLLM）
./target/release/pagevm ask "令牌过期时间从 v1 到 v2 有什么变化？" --no-llm
# OPENAI_API_KEY="sk-..." ./target/release/pagevm ask "对比 auth v1 和 v2 的令牌有效期与错误码"

# 9. 启动内置暗色 Web Inspector 与 REST API
./target/release/pagevm serve --port 7420
```

---

## 一键接入 MCP Server

内置 **17 个原生 MCP 工具**（`vm_stat`、`vm_tree`、`vm_count`、`vm_locate`、`vm_search_pages`、`vm_regex`、`vm_page_in`、`vm_read_lines`、`vm_evict`、`vm_record_evidence`、`vm_verify_quote`、`vm_add_gap`、`vm_resolve_gap`、`vm_state`、`vm_links`、`vm_dupes`、`vm_next`），可直接接入 Claude Code、Claude Desktop、Cursor、Windsurf 与 Antigravity：

```json
{
  "mcpServers": {
    "pagevm": {
      "command": "pagevm",
      "args": ["--store", "/你的项目路径/.pagevm", "mcp", "--budget", "16384"]
    }
  }
}
```

Python 零依赖 SDK 用法见 [`python/README.md`](python/README.md) 与 [`examples/python_rlm_demo.py`](examples/python_rlm_demo.py)。

---

## 坦诚的边界与局限

- **极小语料（`< ~50 KiB`）**：Huffman 小波树与 `C[]` 前缀表存在固定头部开销（约 10 KiB），文件很少时 `.pvm` 会大于原文；到达数百 KiB / MiB 以上后压缩比稳定在 **~42–50%**。
- **纯同义改写（无共享字面词）**：单次字面检索不会自动把“汽车”匹配到“轿车”。建议配合 `pagevm ask` 或 MCP Agent 浏览 `vm_tree` 目录并换词多轮追问（和工程师翻文档的方式一致）。
- **PDF / DOCX 等二进制文档**：请先用 `pdftotext` / `marker` / `docling` 等工具转为保留标题层级的 Markdown 再索引。

## 开源协议

MIT © 2026 [yichen11818](https://github.com/yichen11818)
