"""Recursive Language Model (RLM, arXiv:2512.24601) workspace backed by PageVM FM-Index.

Unlike raw-string RLM scaffolds that scan megabytes in Python on every call,
`RecursiveWorkspace` uses PageVM's compressed BWT self-index for O(|pattern|) probing,
lossless structural page loading, verbatim quote verification, and MemR³ context GC.
"""

from __future__ import annotations

import json
import os
import urllib.request
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, List, Optional

from .client import PageVM

LlmFn = Callable[[str, str], str]


def openai_compatible_llm(
    *,
    model: Optional[str] = None,
    base_url: Optional[str] = None,
    api_key: Optional[str] = None,
    temperature: float = 0.1,
    timeout: int = 90,
) -> LlmFn:
    """Create a zero-dependency callable `(system_prompt, user_prompt) -> text`."""
    resolved_model = model or os.environ.get("PAGEVM_MODEL") or os.environ.get("OPENAI_MODEL") or "gpt-4o-mini"
    resolved_url = (
        base_url
        or os.environ.get("PAGEVM_BASE_URL")
        or os.environ.get("OPENAI_BASE_URL")
        or "https://api.openai.com/v1"
    ).rstrip("/")
    resolved_key = api_key or os.environ.get("PAGEVM_API_KEY") or os.environ.get("OPENAI_API_KEY") or ""

    def _call(system_prompt: str, user_prompt: str) -> str:
        payload = json.dumps(
            {
                "model": resolved_model,
                "temperature": temperature,
                "messages": [
                    {"role": "system", "content": system_prompt},
                    {"role": "user", "content": user_prompt},
                ],
            }
        ).encode("utf-8")
        headers = {"Content-Type": "application/json"}
        if resolved_key:
            headers["Authorization"] = f"Bearer {resolved_key}"
        req = urllib.request.Request(
            f"{resolved_url}/chat/completions", data=payload, headers=headers, method="POST"
        )
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        return str(data["choices"][0]["message"]["content"])

    return _call


@dataclass
class VerifiedClaim:
    claim: str
    quote: str
    verified: bool
    locations: List[Dict[str, Any]] = field(default_factory=list)


class RecursiveWorkspace:
    """Programmable RLM + MemR³ session over a `PageVM` compressed corpus."""

    def __init__(
        self,
        vm: PageVM,
        *,
        llm_fn: Optional[LlmFn] = None,
        budget_tokens: int = 8192,
        max_depth: int = 2,
    ) -> None:
        self.vm = vm
        self.llm_fn = llm_fn
        self.budget_tokens = budget_tokens
        self.max_depth = max_depth
        self.resident: Dict[str, Dict[str, Any]] = {}
        self.evicted_stubs: Dict[str, str] = {}
        self.claims: List[VerifiedClaim] = []
        self.sub_calls: int = 0

    def used_tokens(self) -> int:
        return sum(int(p["page"]["est_tokens"]) for p in self.resident.values())

    def page_in(self, addr: str) -> str:
        """Load an intact structural page into Python working memory under budget."""
        if addr in self.resident:
            return str(self.resident[addr]["content"])
        loaded = self.vm.read_page(addr)
        canonical = loaded["page"]["addr"]
        need = int(loaded["page"]["est_tokens"])
        if need > self.budget_tokens:
            raise ValueError(
                f"page {canonical} (~{need} tokens) exceeds budget {self.budget_tokens}"
            )
        while self.used_tokens() + need > self.budget_tokens and self.resident:
            victim = next(iter(self.resident))
            self.evict(victim, digest="auto-evicted (FIFO/LRU) for RAM budget")
        self.resident[canonical] = loaded
        self.evicted_stubs.pop(canonical, None)
        return str(loaded["content"])

    def evict(self, addr: str, digest: str = "digested and released") -> None:
        """Context GC: drop raw page bytes and retain a 1-line masked stub."""
        if addr in self.resident:
            del self.resident[addr]
            self.evicted_stubs[addr] = digest

    def record_claim(self, claim: str, quote: str, doc: Optional[str] = None) -> VerifiedClaim:
        """Record a claim and verify its verbatim quote directly via FM-Index."""
        check = self.vm.verify_quote(quote, doc=doc)
        vc = VerifiedClaim(
            claim=claim,
            quote=quote,
            verified=bool(check.get("verified", False)),
            locations=list(check.get("locations", [])),
        )
        self.claims.append(vc)
        return vc

    def build_context(self, question: str) -> Dict[str, Any]:
        """Build a zero-LLM deterministic budget-fitted structural context pack."""
        return self.vm.ask(question, budget=self.budget_tokens, no_llm=True)

    def sub_query(
        self,
        addrs: List[str],
        question: str,
        *,
        depth: int = 0,
    ) -> str:
        """RLM recursive fan-out: partition pages across budget-safe sub-LLM calls and reduce."""
        if self.llm_fn is None:
            raise RuntimeError("sub_query requires `llm_fn` (e.g. openai_compatible_llm())")
        if depth > self.max_depth:
            raise RuntimeError(f"recursion depth {depth} exceeded max_depth={self.max_depth}")

        batches: List[List[str]] = []
        cur_batch: List[str] = []
        cur_tokens = 0

        for addr in addrs:
            data = self.vm.read_page(addr)
            tok = int(data["page"]["est_tokens"])
            block = f"--- {data['page']['addr']} (L{data['page']['line_start']}-L{data['page']['line_end']}) ---\n{data['content']}"
            if cur_batch and cur_tokens + tok > self.budget_tokens:
                batches.append(cur_batch)
                cur_batch = []
                cur_tokens = 0
            cur_batch.append(block)
            cur_tokens += tok
        if cur_batch:
            batches.append(cur_batch)

        if not batches:
            return ""

        sys_worker = (
            "Answer ONLY using the provided verbatim structural pages. "
            "Include exact verbatim quotes with [page_addr] so the caller can verify them via FM-Index."
        )
        partials: List[str] = []
        for batch in batches:
            self.sub_calls += 1
            partials.append(
                self.llm_fn(sys_worker, f"QUESTION: {question}\n\n" + "\n\n".join(batch))
            )

        if len(partials) == 1:
            return partials[0]

        self.sub_calls += 1
        reduce_prompt = f"QUESTION: {question}\n\nPARTIAL ANSWERS:\n" + "\n\n---\n\n".join(
            f"[Worker {i+1}]\n{p}" for i, p in enumerate(partials)
        )
        return self.llm_fn(
            "Merge the partial worker findings into one concise, conflict-aware grounded answer preserving exact [page_addr] quotes.",
            reduce_prompt,
        )
