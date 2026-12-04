help: ## show help, shown by default if no target is specified
	@grep -E '^[0-9a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | sort | awk 'BEGIN {FS = ":.*?## "}; {printf "\033[36m%-20s\033[0m %s\n", $$1, $$2}'

lint: ## format check and clippy
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings

test: ## run unit tests
	cargo test

build: ## build release binary
	cargo build --release

install: ## install wret into ~/.cargo/bin
	cargo install --path .
