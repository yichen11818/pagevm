import shutil
import tempfile
import unittest
from pathlib import Path

from pagevm import PageVM, RecursiveWorkspace


class TestPageVMSDK(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="pagevm_py_"))
        self.src = self.tmp / "docs"
        self.src.mkdir()
        (self.src / "spec.md").write_text(
            "---\ntitle: Cache Spec\nversion: 2.0\n---\n\n"
            "# Cache Spec\n\n## Eviction\nDefault policy is LRU with ERR_OOM_501.\n\n"
            "## 中文策略\n当工作内存超过阈值时自动换出冷页面。\n",
            encoding="utf-8",
        )
        self.store_dir = self.tmp / ".pagevm"
        self.vm = PageVM(store=self.store_dir)
        self.vm.index(self.src)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_search_read_verify_and_rlm_workspace(self) -> None:
        st = self.vm.stat()
        self.assertEqual(st["live_docs"], 1)
        self.assertEqual(self.vm.count("ERR_OOM_501"), 1)
        self.assertEqual(self.vm.count("自动换出冷页面"), 1)

        hits = self.vm.search_pages("LRU eviction ERR_OOM_501")
        self.assertGreaterEqual(len(hits), 1)
        self.assertEqual(hits[0]["title"], "Eviction")

        ws = RecursiveWorkspace(self.vm, budget_tokens=2048)
        txt = ws.page_in(hits[0]["page_addr"])
        self.assertIn("ERR_OOM_501", txt)

        ok = ws.record_claim("Policy is LRU", "Default policy is LRU with ERR_OOM_501.")
        bad = ws.record_claim("Policy is FIFO", "Default policy is FIFO.")
        self.assertTrue(ok.verified)
        self.assertFalse(bad.verified)

        ws.evict(hits[0]["page_addr"], digest="LRU recorded")
        self.assertEqual(ws.used_tokens(), 0)
        self.assertIn(hits[0]["page_addr"], ws.evicted_stubs)

        # Fake deterministic sub-LLM reducer test
        ws_llm = RecursiveWorkspace(
            self.vm,
            llm_fn=lambda sys_p, usr_p: f"SUB_OK({len(usr_p)})",
            budget_tokens=2048,
        )
        out = ws_llm.sub_query(["spec.md#p0"], "What is the policy?")
        self.assertTrue(out.startswith("SUB_OK("))
        self.assertEqual(ws_llm.sub_calls, 1)

        # Lossless export roundtrip straight from compressed .pvm self-index
        restored = self.tmp / "restored"
        exp = self.vm.export(restored)
        self.assertEqual(exp["docs_exported"], 1)
        self.assertEqual(exp["sha256_verified"], 1)
        self.assertEqual(exp["sha256_mismatches"], 0)
        self.assertEqual(
            (restored / "spec.md").read_text(encoding="utf-8"),
            (self.src / "spec.md").read_text(encoding="utf-8"),
        )


if __name__ == "__main__":
    unittest.main()
