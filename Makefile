# Short commands for people who do not live in Rust day to day.
# `cargo` is the Rust build tool. `cargo test` builds the code and runs tests.
# `cargo run -p boombox-app` builds the desktop app and starts it.

.PHONY: run test fmt

run:
	cargo run -p boombox-app

test:
	cargo test --workspace

fmt:
	cargo fmt --all
