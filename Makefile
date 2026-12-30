SHELL := /bin/bash
REPO_ROOT := $(dir $(abspath $(lastword $(MAKEFILE_LIST))))
SERVICE := $(REPO_ROOT)scripts/dev/service.sh
# RESTART=1 also stops the running runtime owner after installing.
INSTALL_RESTART := $(if $(filter 1,$(RESTART)),--restart-runtime$(if $(filter 1,$(DISCONNECT_AGENTS)), --disconnect-agents))
RESTART_FLAGS := $(if $(filter 1,$(FORCE)),--force)$(if $(filter 1,$(DISCONNECT_AGENTS)), --disconnect-agents)

.DEFAULT_GOAL := help

.PHONY: help \
	build install upgrade setup firefox cli \
	firefox-start firefox-stop \
	restart start stop reload verify status \
	fmt lint test test-browsers-setup test-browsers test-browsers-chromium test-browsers-firefox \
	fingerprint-dogfood fingerprint-collectors fingerprint-collectors-headed fingerprint-collectors-firefox \
	behavioral-benchmark behavioral-e2e behavioral-dogfood

help:
	@echo "bobby-browser make targets"
	@echo
	@echo "Setup"
	@echo "  build      release-build bobby (./target/release/bobby)"
	@echo "  install    build and install the CLI and gateways, preserving settings"
	@echo "  upgrade    refresh the installed binaries (RESTART=1 stops the running runtime)"
	@echo "  setup      first-time onboarding for the agent host and Firefox companion"
	@echo "  firefox    build + install Firefox companion only"
	@echo "  cli        build + install bobby (+ mcp-gateway) onto PATH"
	@echo
	@echo "Firefox (local agents use stdio — no HTTP serve required)"
	@echo "  firefox-start  launch Bobby Firefox with --remote-debugging-port (then Pair)"
	@echo "  firefox-stop   quit that Firefox (also boots out a legacy KeepAlive agent)"
	@echo
	@echo "Runtime (the shared runtime owner behind bobby mcp-stdio; not the launchd service below)"
	@echo "  restart    restart the running runtime owner with the installed bobby; asks before disconnecting attached agents"
	@echo "             (FORCE=1 terminates a hung owner; DISCONNECT_AGENTS=1 skips the question, also for make install RESTART=1)"
	@echo
	@echo "Optional HTTP (launchd) — only if you need bobby serve over the network"
	@echo "  start          start bobby serve MCP HTTP (com.bobby_browser.serve)"
	@echo "  stop           stop it for real (bootout; kill alone respawns)"
	@echo "  reload         build, restart bobby serve, verify MCP handshake"
	@echo "  verify         restart and verify without rebuilding"
	@echo "  status         launchd state, port health, binary freshness"
	@echo
	@echo "Quality"
	@echo "  fmt        cargo fmt --all"
	@echo "  lint       cargo clippy --workspace --all-targets -- -D warnings"
	@echo "  test       cargo test --workspace"
	@echo "  test-browsers-setup  one-time scoped Firefox test profile + test native host (never the live host)"
	@echo "  test-browsers        headless Chromium and Firefox suites on local fixture pages"
	@echo
	@echo "Fingerprint dogfood"
	@echo "  fingerprint-dogfood              live Chromium collector probe (needs Chrome)"
	@echo "  fingerprint-collectors           public fingerprint detector pages on Chromium (needs Chrome)"
	@echo "  fingerprint-collectors-headed    same, headed Chrome (needs GUI)"
	@echo "  fingerprint-collectors-firefox   same on Firefox with the test profile (run make test-browsers-setup)"
	@echo
	@echo "Behavioral dogfood"
	@echo "  behavioral-benchmark   offline interaction biometric scores"
	@echo "  behavioral-e2e         multi-seed gates + companion BiDi (FakeBidi; no browser)"
	@echo "  behavioral-dogfood     live Firefox behavioral probe (needs BOBBY_FIREFOX_*)"
	@echo
	@echo "Notes"
	@echo "  Local agents: host spawns bobby mcp-stdio (wired by install). No daemon."
	@echo "  Config: ./config.toml   Credentials: OS config dir/bobby-browser/"
	@echo "  After install: bobby doctor   (bobby doctor --fix repairs host entries)"
	@echo "  Set BOBBY_BROWSER_TOKEN to include the MCP handshake in reload/verify."
	@echo "  Non-interactive full setup:"
	@echo "    ./target/release/bobby install --host claude --skill --cli --yes"
	@echo "  Update an existing install: make upgrade   (RESTART=1 stops the running runtime owner)"
	@echo "  Companion only:  make firefox && make firefox-start  # then Pair"
	@echo "  CLI on PATH:     make install"

# ---------------------------------------------------------------------------
# Setup
# ---------------------------------------------------------------------------

build:
	cargo build --release --manifest-path $(REPO_ROOT)Cargo.toml -p bobby-browser

# Explicit onboarding builds bobby + the gateways and the Firefox companion:
# PATH binaries (bobby, mcp-gateway, acp-gateway), companion, host config,
# credential. With a terminal on stdin and stdout it runs the checklist; without
# one it runs `bobby install --yes` (the same defaults, unattended). A running
# runtime owner keeps serving its old build: `bobby install` prints its pid when
# the installed bobby changed; RESTART=1 stops it so the next agent connection
# starts the new build (attached agents disconnect).
setup:
	cargo build --release --manifest-path $(REPO_ROOT)Cargo.toml -p bobby-browser -p mcp-gateway -p acp-gateway
	pnpm --filter @cavi-ai/bobby-firefox-companion build
	if [ -t 0 ] && [ -t 1 ]; then \
		$(REPO_ROOT)target/release/bobby install $(INSTALL_RESTART); \
	else \
		$(REPO_ROOT)target/release/bobby install --yes $(INSTALL_RESTART); \
	fi

# Build the companion extension and install it (native host + extension copy).
# Does not touch host MCP configs or the bootstrap credential.
firefox:
	cargo build --release --manifest-path $(REPO_ROOT)Cargo.toml -p bobby-browser
	pnpm --filter @cavi-ai/bobby-firefox-companion build
	$(REPO_ROOT)target/release/bobby install --companion

# Install or upgrade the binaries on PATH through the same CLI operation.
install upgrade: cli

cli:
	cargo build --release --manifest-path $(REPO_ROOT)Cargo.toml -p bobby-browser -p mcp-gateway -p acp-gateway
	$(REPO_ROOT)target/release/bobby install --cli $(INSTALL_RESTART)

# Restart the shared runtime owner with the `bobby` on PATH (the installed
# build), so a new install or changed configuration takes effect. Attached
# agents disconnect. Unrelated to the launchd start/stop/reload targets below.
restart:
	@command -v bobby >/dev/null 2>&1 || { echo "bobby is not on PATH; run make install first"; exit 1; }
	bobby runtime restart $(RESTART_FLAGS)

# ---------------------------------------------------------------------------
# Firefox (direct launch — not launchd)
# ---------------------------------------------------------------------------

FIREFOX_START := $(REPO_ROOT)scripts/dev/firefox-start.sh

firefox-start:
	@$(FIREFOX_START) start

firefox-stop:
	@$(FIREFOX_START) stop

# ---------------------------------------------------------------------------
# Optional HTTP serve (launchd) — local agents use mcp-stdio instead
# ---------------------------------------------------------------------------

# The service keeps serving whatever binary existed when launchd last started
# it, so a rebuild alone changes nothing. Always go through reload/verify.
# KeepAlive=true: `kill` respawns — use `make stop` (bootout) to shut down.
start:
	@$(SERVICE) start

stop:
	@$(SERVICE) stop

reload:
	@$(SERVICE) reload

verify:
	@$(SERVICE) verify

status:
	@$(SERVICE) status

# ---------------------------------------------------------------------------
# Quality
# ---------------------------------------------------------------------------

fmt:
	cargo fmt --all --manifest-path $(REPO_ROOT)Cargo.toml

lint:
	cargo clippy --manifest-path $(REPO_ROOT)Cargo.toml --workspace --all-targets -- -D warnings

test:
	cargo test --manifest-path $(REPO_ROOT)Cargo.toml --workspace

# Real-browser suites on local fixture pages, headless, against a scoped test
# profile and test native host only (never the live bobby setup). Run
# test-browsers-setup once; it installs only the test host manifest.
TEST_BROWSERS_DIR := $(REPO_ROOT).tmp/test-browsers
# One test host per checkout, so suites in separate checkouts never share one.
TEST_BROWSERS_HOST := com.bobby_browser.companion.scope_$(shell printf %s '$(REPO_ROOT)' | shasum -a 256 | cut -c1-16)
export TEST_BROWSERS_HOST
ifeq ($(shell uname -s),Darwin)
TEST_BROWSERS_MANIFEST := $(HOME)/Library/Application Support/Mozilla/NativeMessagingHosts/$(TEST_BROWSERS_HOST).json
TEST_BROWSERS_FIREFOX := /Applications/Firefox Developer Edition.app/Contents/MacOS/firefox
else
TEST_BROWSERS_MANIFEST := $(HOME)/.mozilla/native-messaging-hosts/$(TEST_BROWSERS_HOST).json
TEST_BROWSERS_FIREFOX := $(shell command -v firefox)
endif

# CI runs the same targets: it overrides the suites, the profile (the prefill
# suite keeps a fresh one), and headless (0 under xvfb).
TEST_BROWSERS_PROFILE ?= $(TEST_BROWSERS_DIR)/firefox-profile
TEST_BROWSERS_HEADLESS ?= 1
TEST_BROWSERS_FIREFOX_SUITES ?= --test site_regressions_firefox --test journeys_firefox --test firefox_extension_lifecycle

test-browsers-setup:
	@$(REPO_ROOT)scripts/dev/test-browsers-setup.sh

test-browsers: test-browsers-chromium test-browsers-firefox

test-browsers-chromium:
	cargo test --manifest-path $(REPO_ROOT)Cargo.toml -p runtime-tests --locked \
		--test site_regressions_chromium --test journeys_chromium \
		-- --ignored --test-threads=1

test-browsers-firefox:
	@[ -f "$(TEST_BROWSERS_MANIFEST)" ] || { echo "test native host missing: run make test-browsers-setup"; exit 1; }
	BOBBY_FIREFOX_HEADLESS="$(TEST_BROWSERS_HEADLESS)" BOBBY_FIREFOX_BIN="$(TEST_BROWSERS_FIREFOX)" \
		BOBBY_FIREFOX_PROFILE="$(TEST_BROWSERS_PROFILE)" \
		BOBBY_COMPANION_EXTENSION="$(TEST_BROWSERS_DIR)/extension" \
		BOBBY_FIREFOX_PROOF_DIR="$(TEST_BROWSERS_DIR)" \
		cargo test --manifest-path $(REPO_ROOT)Cargo.toml -p runtime-tests --locked \
		$(TEST_BROWSERS_FIREFOX_SUITES) \
		-- --ignored --test-threads=1

# ---------------------------------------------------------------------------
# Dogfood
# ---------------------------------------------------------------------------

fingerprint-dogfood:
	cargo test -p worker-pool --test fingerprint_conformance -- --ignored --nocapture

fingerprint-collectors:
	cargo test -p worker-pool --test fingerprint_conformance chromium_production_collector_dogfood -- --ignored --nocapture

fingerprint-collectors-headed:
	BOBBY_FP_HEADED=1 cargo test -p worker-pool --test fingerprint_conformance chromium_production_collector_dogfood -- --ignored --nocapture

fingerprint-collectors-firefox:
	@[ -f "$(TEST_BROWSERS_MANIFEST)" ] || { echo "test native host missing: run make test-browsers-setup"; exit 1; }
	BOBBY_FIREFOX_HEADLESS="$(TEST_BROWSERS_HEADLESS)" BOBBY_FIREFOX_BIN="$(TEST_BROWSERS_FIREFOX)" \
		BOBBY_FIREFOX_PROFILE="$(TEST_BROWSERS_PROFILE)" \
		BOBBY_COMPANION_EXTENSION="$(TEST_BROWSERS_DIR)/extension" \
		BOBBY_FIREFOX_PROOF_DIR="$(TEST_BROWSERS_DIR)" \
		cargo test --manifest-path $(REPO_ROOT)Cargo.toml -p runtime-tests --locked \
		--test fingerprint_firefox -- --ignored --nocapture --test-threads=1

behavioral-benchmark:
	cargo test -p behavioral-engine --test benchmark -- --nocapture

behavioral-e2e:
	cargo test -p behavioral-engine --test e2e -- --nocapture
	cargo test -p firefox-companion --test behavioral_e2e -- --nocapture

behavioral-dogfood:
	@$(REPO_ROOT)scripts/dev/behavioral-firefox.sh
