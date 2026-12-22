.PHONY: build build-frontend test test-rust test-pipeline test-frontend lint lint-rust lint-frontend

PYTHON := pipeline/.venv/bin/python
PYTEST := pipeline/.venv/bin/pytest

lint-frontend:
	npm --prefix apps/reader-tauri run check

lint-rust:
	cargo clippy --workspace --all-targets -- -D warnings

lint: lint-frontend lint-rust

build-frontend:
	npm --prefix apps/reader-tauri run build

test-frontend:
	npm --prefix apps/reader-tauri run check
	npm --prefix apps/reader-tauri run test
	npm --prefix apps/reader-tauri run build

build: build-frontend
	cargo build --workspace

test-rust: build-frontend
	cargo test --workspace

test-pipeline: build
	$(PYTEST) pipeline/tests

test: test-frontend test-rust test-pipeline
