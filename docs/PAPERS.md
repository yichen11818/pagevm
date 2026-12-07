# Research Foundations

PageVM synthesizes four recent papers that challenge the assumptions of traditional `chunk → embed → vector DB → one-shot top-k` RAG:

| Paper | Venue / arXiv | Core Idea Adopted in PageVM | Implementation |
| --- | --- | --- | --- |
| **Infini-gram mini: Exact n-gram Search at the Internet Scale with FM-Index** | [arXiv:2506.12229](https://arxiv.org/abs/2506.12229) (2025) | Compressed FM-Index self-index (~44% of raw size) with `O(|pattern|)` exact substring search & continuation frequencies — zero chunking, zero vectors. | `src/index/{sais,bitvec,packed,wavelet,fm}.rs` |
| **MemR³: Knowing What is Missing — Efficient Conversational Memory via Explicit Evidence-Gap Tracking** | [arXiv:2512.20237](https://arxiv.org/abs/2512.20237) (2025) | Closed-loop stateful controller tracking grounded evidence vs. unresolved gaps, masking digested history to avoid context bloat. | `src/engine/{pager,agent}.rs` |
| **Recursive Language Models (RLMs)** | [arXiv:2512.24601](https://arxiv.org/abs/2512.24601) (2025) | Treat the corpus as an external addressable environment inspected programmatically, with recursive `sub_query` fan-outs over budget-bounded slices. | `src/engine/{rlm,agent}.rs`, `python/pagevm/rlm.py` |
| **Sleep-time Compute** | [arXiv:2504.13171](https://arxiv.org/abs/2504.13171) (2025) | Shift consolidation compute offline: compact segments, discover duplicates/version conflicts, pre-summarize high-level nodes, and compile a living wiki before queries arrive. | `src/engine/sleep.rs` |

## Additional Classical Algorithms

- **SA-IS**: G. Nong, S. Zhang, W. H. Chan, *"Linear Suffix Array Construction by Almost Pure Induced-Sorting"* (DCC 2009).
- **Kasai LCP**: T. Kasai et al., *"Linear-Time Longest-Common-Prefix Computation in Suffix Arrays and Its Applications"* (CPM 2001).
- **LCP Interval Scanning**: M. I. Abouelhoda, S. Kurtz, E. Ohlebusch, *"Replacing suffix trees with enhanced suffix arrays"* (J. Discrete Algorithms 2004).
- **FM-Index**: P. Ferragina, G. Manzini, *"Opportunistic Data Structures with Applications"* (FOCS 2000).
- **Huffman-Shaped Wavelet Trees**: R. Grossi, A. Gupta, J. S. Vitter, *"High-order entropy-compressed text indexes"* (SODA 2003).

## Related Open-Source Context

- **PageIndex** (`VectifyAI/PageIndex`) popularized vectorless tree-structured TOC navigation. PageVM complements this direction by eliminating expensive per-document LLM ingestion requirements, adding sub-millisecond `O(|pattern|)` FM-Index exact search and lossless BWT storage, verifying verbatim quotes, and introducing MemR³ working-memory GC.
- **LMCache** / **Mooncake** / **RetrievalAttention** explore virtual memory at the *GPU KV-cache tensor* layer for self-hosted models. PageVM deliberately operates as a **model-agnostic** virtual memory layer so it works identically with Claude, GPT, Gemini, DeepSeek, Ollama, and vLLM — and pairs cleanly with prefix-cached inference engines.
