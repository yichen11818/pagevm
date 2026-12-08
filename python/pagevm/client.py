"""Subprocess JSON client wrapping the `pagevm` Rust single binary (zero dependencies)."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any, Dict, List, Optional, Union


class PageVMError(RuntimeError):
    """Raised when the underlying `pagevm` CLI returns a non-zero exit code."""


class PageVM:
    """High-level typed Python wrapper over a `.pagevm` virtual memory store."""

    def __init__(
        self,
        store: Union[str, Path] = ".pagevm",
        binary: Optional[Union[str, Path]] = None,
    ) -> None:
        self.store = str(store)
        self.binary = self._resolve_binary(binary)

    @staticmethod
    def _resolve_binary(explicit: Optional[Union[str, Path]]) -> str:
        if explicit is not None:
            return str(explicit)
        env_bin = os.environ.get("PAGEVM_BIN")
        if env_bin:
            return env_bin
        found = shutil.which("pagevm")
        if found:
            return found
        # Fallback to local Cargo release/debug builds inside a source checkout.
        repo_root = Path(__file__).resolve().parents[2]
        for rel in (
            "target/release/pagevm.exe",
            "target/release/pagevm",
            "target/debug/pagevm.exe",
            "target/debug/pagevm",
        ):
            cand = repo_root / rel
            if cand.exists():
                return str(cand)
        return "pagevm"

    def _run_json(self, args: List[str], allow_exit_codes: tuple[int, ...] = (0,)) -> Any:
        cmd = [self.binary, "--store", self.store, "--json", *args]
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
        if proc.returncode not in allow_exit_codes:
            raise PageVMError(
                f"command {' '.join(cmd)} failed (exit {proc.returncode}): {proc.stderr.strip()}"
            )
        out = proc.stdout.strip()
        if not out:
            return {}
        return json.loads(out)

    def index(
        self,
        path: Union[str, Path],
        *,
        sa_rate: int = 32,
        isa_rate: int = 64,
        max_file_mb: int = 32,
        max_segment_mb: int = 0,
        no_dupes: bool = False,
        prune: bool = False,
        no_ignore: bool = False,
    ) -> Dict[str, Any]:
        args = [
            "index",
            str(path),
            "--sa-rate",
            str(sa_rate),
            "--isa-rate",
            str(isa_rate),
            "--max-file-mb",
            str(max_file_mb),
        ]
        if max_segment_mb > 0:
            args.extend(["--max-segment-mb", str(max_segment_mb)])
        if no_dupes:
            args.append("--no-dupes")
        if prune:
            args.append("--prune")
        if no_ignore:
            args.append("--no-ignore")
        return self._run_json(args)

    def remove(self, doc: str) -> Dict[str, Any]:
        return self._run_json(["remove", doc])

    def stat(self) -> Dict[str, Any]:
        return self._run_json(["stat"])

    def tree(self, path_filter: str = "", depth: int = 3) -> List[Dict[str, Any]]:
        args = ["tree"]
        if path_filter:
            args.append(path_filter)
        args.extend(["--depth", str(depth)])
        return self._run_json(args)

    def count(self, pattern: str, *, ignore_case: bool = False) -> int:
        args = ["count", pattern]
        if ignore_case:
            args.append("--ignore-case")
        return int(self._run_json(args)["count"])

    def locate(
        self,
        pattern: str,
        *,
        ignore_case: bool = False,
        limit: int = 15,
    ) -> Dict[str, Any]:
        args = ["search", pattern, "--exact", "--limit", str(limit)]
        if ignore_case:
            args.append("--ignore-case")
        return self._run_json(args)

    def search_pages(self, query: str, *, limit: int = 10) -> List[Dict[str, Any]]:
        res = self._run_json(["search", query, "--limit", str(limit)])
        return list(res.get("hits", []))

    def regex(self, pattern: str, *, limit: int = 15) -> List[Dict[str, Any]]:
        res = self._run_json(["search", pattern, "--regex", "--limit", str(limit)])
        return list(res.get("hits", []))

    def next_continuations(self, prefix: str, *, limit: int = 10) -> Dict[str, Any]:
        return self._run_json(["search", prefix, "--next", "--limit", str(limit)])

    def read_page(self, page_addr: str) -> Dict[str, Any]:
        return self._run_json(["read", page_addr])

    def read_lines(self, doc: str, start: int, end: int) -> str:
        res = self._run_json(["read", doc, "--lines", f"{start}-{end}"])
        return str(res.get("content", ""))

    def verify_quote(self, quote: str, doc: Optional[str] = None) -> Dict[str, Any]:
        args = ["verify", quote]
        if doc:
            args.extend(["--doc", doc])
        # `verify` exits 0 when verified and 2 when unverified (in non-json mode)
        return self._run_json(args, allow_exit_codes=(0, 2))["verification"]

    def links(self, doc: str) -> Dict[str, Any]:
        return self._run_json(["links", doc])

    def dupes(self, *, limit: int = 15) -> List[Dict[str, Any]]:
        return self._run_json(["dupes", "--limit", str(limit)])

    def eval(self, script: str) -> List[Dict[str, Any]]:
        return self._run_json(["eval", script])

    def export(self, out_dir: Union[str, Path], *, verify: bool = True) -> Dict[str, Any]:
        args = ["export", str(out_dir)]
        if not verify:
            args.append("--no-verify")
        return self._run_json(args)

    def sleep(
        self,
        *,
        min_dupe_len: int = 120,
        wiki: bool = True,
        consolidate: bool = False,
        max_pages: int = 40,
    ) -> Dict[str, Any]:
        args = [
            "sleep",
            "--min-dupe-len",
            str(min_dupe_len),
            "--max-pages",
            str(max_pages),
        ]
        if not wiki:
            args.append("--no-wiki")
        if consolidate:
            args.append("--consolidate")
        return self._run_json(args)

    def ask(
        self,
        question: str,
        *,
        budget: int = 8192,
        max_steps: int = 10,
        no_llm: bool = False,
        model: Optional[str] = None,
        base_url: Optional[str] = None,
    ) -> Dict[str, Any]:
        args = ["ask", question, "--budget", str(budget), "--max-steps", str(max_steps)]
        if no_llm:
            args.append("--no-llm")
        if model:
            args.extend(["--model", model])
        if base_url:
            args.extend(["--base-url", base_url])
        return self._run_json(args)
