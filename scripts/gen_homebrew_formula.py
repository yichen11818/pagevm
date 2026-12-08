#!/usr/bin/env python3
"""Generate a Homebrew Formula (`pagevm.rb`) from a PageVM GitHub Release SHA256SUMS.txt.

Zero third-party dependencies (Python 3.9+ standard library).

Examples:
    # From a local SHA256SUMS.txt downloaded from GitHub Releases
    python scripts/gen_homebrew_formula.py --version 0.6.0 --checksums SHA256SUMS.txt -o Formula/pagevm.rb

    # Fetch directly from a published GitHub Release tag
    python scripts/gen_homebrew_formula.py --version 0.6.0 -o Formula/pagevm.rb
"""

from __future__ import annotations

import argparse
import pathlib
import sys
import urllib.request

REPO = "yichen11818/pagevm"
REQUIRED_ASSETS = {
    "macos_arm64": "pagevm-macos-arm64.tar.gz",
    "macos_x86_64": "pagevm-macos-x86_64.tar.gz",
    "linux_x86_64": "pagevm-linux-x86_64.tar.gz",
}


def parse_checksums(text: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) < 2:
            continue
        digest = parts[0].lower()
        name = parts[-1].lstrip("*")
        if len(digest) == 64 and all(c in "0123456789abcdef" for c in digest):
            out[name] = digest
    return out


def fetch_checksums(repo: str, tag: str) -> str:
    url = f"https://github.com/{repo}/releases/download/{tag}/SHA256SUMS.txt"
    req = urllib.request.Request(url, headers={"User-Agent": "pagevm-homebrew-gen"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return resp.read().decode("utf-8")


def render_formula(repo: str, version: str, sums: dict[str, str]) -> str:
    tag = f"v{version}"
    base = f"https://github.com/{repo}/releases/download/{tag}"
    return f'''class Pagevm < Formula
  desc "Virtual Memory for LLMs — zero-chunk, zero-vector FM-Index knowledge engine"
  homepage "https://yichen11818.github.io/pagevm/"
  version "{version}"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "{base}/{REQUIRED_ASSETS["macos_arm64"]}"
      sha256 "{sums[REQUIRED_ASSETS["macos_arm64"]]}"
    else
      url "{base}/{REQUIRED_ASSETS["macos_x86_64"]}"
      sha256 "{sums[REQUIRED_ASSETS["macos_x86_64"]]}"
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "{base}/{REQUIRED_ASSETS["linux_x86_64"]}"
      sha256 "{sums[REQUIRED_ASSETS["linux_x86_64"]]}"
    end
  end

  def install
    bin.install "pagevm"
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/pagevm --version")
    (testpath/"kb/hello.md").write("# Spec\\nToken TTL is 15 minutes.\\n")
    system bin/"pagevm", "--store", testpath/".pagevm", "index", testpath/"kb"
    out = shell_output("#{{bin}}/pagevm --store #{{testpath}}/.pagevm count '15 minutes' --json")
    assert_match '"count": 1', out
  end
end
'''


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate Homebrew Formula for PageVM")
    parser.add_argument("--version", required=True, help="Release version without leading v (e.g. 0.6.0)")
    parser.add_argument("--repo", default=REPO, help=f"GitHub owner/repo (default: {REPO})")
    parser.add_argument("--checksums", type=pathlib.Path, help="Local SHA256SUMS.txt path (fetches from GitHub if omitted)")
    parser.add_argument("-o", "--output", type=pathlib.Path, help="Write formula to file instead of stdout")
    args = parser.parse_args()

    version = args.version.lstrip("v")
    tag = f"v{version}"

    if args.checksums is not None:
        raw = args.checksums.read_text(encoding="utf-8")
    else:
        raw = fetch_checksums(args.repo, tag)

    sums = parse_checksums(raw)
    missing = [name for name in REQUIRED_ASSETS.values() if name not in sums]
    if missing:
        print(f"error: missing checksum entries in SHA256SUMS.txt: {', '.join(missing)}", file=sys.stderr)
        return 1

    formula = render_formula(args.repo, version, sums)
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(formula, encoding="utf-8", newline="\n")
        print(f"wrote {args.output} for {tag}")
    else:
        sys.stdout.write(formula)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
