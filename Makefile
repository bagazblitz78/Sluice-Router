.PHONY: build test check fmt lint chaos bench docker configs
build:
	cargo build --release --workspace
test:
	cargo test --workspace
fmt:
	cargo fmt --all
lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings
configs: build
	./scripts/check-configs.sh
check: lint test configs
chaos: build
	./target/release/sluice chaos test
bench: build
	./target/release/sluice benchmark --report bench-report.json
docker:
	docker build -f deploy/docker/Dockerfile -t sluice:local .
