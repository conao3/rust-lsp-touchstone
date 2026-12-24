.PHONY: check
check: sync
	nix fmt -- --ci
	cargo clippy --all-targets -- -D warnings
	lake -d .leanfran/rust/workspace build --wfail
	leankeel --output text source check-source --config leankeel.toml --paths .leanfran/rust/workspace/LeanRustGen/Embed
	git diff --exit-code -- .leanfran leanfran.manifest.json
	test -z "$$(git ls-files --others --exclude-standard -- .leanfran leanfran.manifest.json)"
	cargo test

.PHONY: sync
sync:
	leanfran --lang rust sync

.PHONY: audit
audit: sync
	lake -d audit build --wfail

# Runs eglot, lsp-mode, Neovim, Helix and VS Code against the strict server and against
# rust-analyzer behind the proxy and prints the findings of each session (tests/editors/run.sh).
.PHONY: check-editors
check-editors:
	nix develop .#editors --command bash -c 'cargo build && tests/editors/run.sh'

# Runs the web UI in Chromium; `npx --prefix tests/ui playwright install chromium` installs it.
.PHONY: check-ui
check-ui:
	cargo build
	npm ci --prefix tests/ui
	npm test --prefix tests/ui

.PHONY: fmt
fmt:
	nix fmt

.PHONY: build
build:
	cargo build --release
