.PHONY: help build user-install clean fmt lint lint-fix test test-e2e check check-platforms deps deps-check \
	changelog-validate changelog-test install-test image-tools-test gui-page-test
.DEFAULT_GOAL := help

USER_INSTALL_VERSION := v0.0.1-dev.$(shell date -u +%Y%m%d%H%M%S)
USER_INSTALL_ARCHIVE := $(abspath build/user-install/agent-$(USER_INSTALL_VERSION).tar.gz)
USER_INSTALL_BIN_DIR := $(abspath $(or $(CARGO_TARGET_DIR),target)/user-install)

PACKAGES := \
	-p agent \
	-p agent-gui \
	-p common \
	-p sandbox-authorization \
	-p sandbox \
	-p sandbox-worktree \
	-p sandbox-microsandbox
PORTABLE_PACKAGES := \
	-p common \
	-p sandbox \
	-p sandbox-authorization \
	-p agent \
	-p agent-gui \
	-p sandbox-microsandbox

help: ## Show this help message
	@echo 'Usage: make [target]'
	@echo ''
	@echo 'Available targets:'
	@grep -E '^[a-zA-Z0-9_-]+:.*?## .*$$' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-20s %s\n", $$1, $$2}'

build: ## Build all Rust crates
	@echo "Building Rust crates..."
	@cargo build $(PACKAGES) --all-targets --locked
	@echo "✓ Build successful"

user-install: ## Build, package and install agentctl, agentd and agent-gui for the current user; requires Node.js
ifeq ($(OS),Windows_NT)
	@powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$(abspath agentctl/make-user-install.ps1)"
else
	@echo "Building agentctl $(USER_INSTALL_VERSION)..."
	@cd gui/web && npm ci --no-audit --no-fund --silent && npm run --silent build
	@AGENT_VERSION=$(USER_INSTALL_VERSION) cargo build --profile user-install --locked -p agent -p agent-gui --bins
	@AGENT_PACKAGE_COMPRESSION_LEVEL=1 ./agentctl/package.sh "$(USER_INSTALL_ARCHIVE)" "$(USER_INSTALL_BIN_DIR)"
	@AGENT_VERSION=$(USER_INSTALL_VERSION) AGENT_LOCAL_ARCHIVE="$(USER_INSTALL_ARCHIVE)" ./agentctl/install.sh
endif

clean: ## Clean Rust build artifacts
	@echo "Cleaning Rust build artifacts..."
	@cargo clean $(PACKAGES)
	@echo "✓ Cleaned"

fmt: ## Format Rust code
	@echo "Formatting Rust code..."
	@cargo fmt $(PACKAGES)
	@echo "✓ Code formatted"

lint: ## Run strict Clippy analysis
	@echo "Linting Rust crates..."
	@cargo clippy $(PACKAGES) --all-targets --all-features --locked
	@echo "✓ Lint passed"

lint-fix: ## Apply safe Clippy fixes
	@echo "Applying Clippy fixes to Rust crates..."
	@cargo clippy $(PACKAGES) --all-targets --all-features --fix --allow-dirty --locked
	@echo "✓ Lint fixes applied"

test: changelog-test install-test image-tools-test ## Run all tests; requires Node.js, Python 3, and the OpenSSH client on Unix
	@echo "Testing Rust crates..."
	@cargo test $(PACKAGES) --all-targets --locked
	@$(MAKE) --no-print-directory gui-page-test
	@echo "✓ Tests passed"

gui-page-test: ## Type-check and test agent-gui's page against the types `cargo test` generates
	@cd gui/web && npm ci --no-audit --no-fund --silent && npm run --silent check && npm test --silent

changelog-validate: ## Check that agentctl/CHANGELOG.md has the expected structure
	@./agentctl/changelog.sh validate

changelog-test: ## Run the changelog.sh tests
	@./agentctl/changelog_test.sh

install-test: ## Run the install.sh release lookup tests
	@./agentctl/install_test.sh

image-tools-test: ## Run the unit tests of the base image's `desktop` and `media` commands
	@python3 -B -m unittest discover -q -s images/agentctl-base/features/desktop/tests
	@python3 -B -m unittest discover -q -s images/agentctl-base/features/browser/tests

test-e2e: ## Run integration tests that require Docker, Internet access, KVM, Node.js, tmux and script
	@echo "Running end-to-end tests..."
	@cargo test -p agent --lib --locked -- --ignored
	@cargo test -p sandbox-microsandbox --tests --locked -- --ignored
	@echo "✓ End-to-end tests passed"

deps: ## Print the workspace dependency graph
	@cargo tree $(PACKAGES) --locked

deps-check: ## Check for unused direct dependencies
	@cargo machete --with-metadata .
	@git diff --exit-code -- ':(top)Cargo.lock'

check: fmt lint build test test-e2e deps-check changelog-validate ## Run all local checks
	@echo "✓ All checks passed"

check-platforms: ## Check portable code on the current native host (CI covers every supported host)
	@cargo clippy $(PORTABLE_PACKAGES) --all-targets --all-features --locked
