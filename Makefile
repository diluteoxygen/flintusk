.PHONY: check
check:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo test
	cargo check --workspace --all-targets --target x86_64-pc-windows-gnu
