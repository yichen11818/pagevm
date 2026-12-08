## Summary
- What does this PR change and why?

## Checks
- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo test`
- [ ] If touching Python SDK: `PYTHONPATH=./python python -m unittest discover -s python/tests -v`
- [ ] If touching `.pvm` format or hot paths: attached `pagevm bench` before/after numbers
- [ ] Zero unnecessary external dependencies added
