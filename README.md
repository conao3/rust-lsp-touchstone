<p align="center">
  <img src="docs/assets/banner.png" alt="lsp-touchstone: a strict LSP client, server and checking proxy for testing Language Server Protocol implementations" width="880">
</p>

<p align="center"><strong>Test your language server and your editor against the LSP specification</strong></p>

<p align="center">
  <a href="https://github.com/conao3/rust-lsp-touchstone/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-lsp-touchstone/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="https://crates.io/crates/lsp-touchstone"><img src="https://img.shields.io/crates/v/lsp-touchstone" alt="crates.io"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-lsp-touchstone" alt="License: Apache-2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-edition%202024-orange" alt="Rust edition 2024"></a>
  <a href="spec/README.md"><img src="https://img.shields.io/badge/LSP-3.18.0-blue" alt="LSP 3.18.0"></a>
  <a href="https://github.com/conao3/rust-lsp-touchstone/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-lsp-touchstone?style=flat" alt="GitHub stars"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> |
  <a href="#modes">Modes</a> |
  <a href="#what-it-checks">Checks</a> |
  <a href="docs/usage.md">Usage</a> |
  <a href="docs/rules.md">Rules</a> |
  <a href="docs/editors.md">Editors</a> |
  <a href="docs/agents.md">Agents</a>
</p>

# lsp-touchstone

An editor that never answers a server request or a language server that returns positions in the wrong encoding breaks silently until it meets a strict counterpart. `lsp-touchstone` acts as that strict counterpart, validating every frame against the LSP 3.18.0 meta model and naming the exact message and violated rule.

## Quick Start

Install from crates.io (or run via Nix) and score an LSP client or language server in one command:

```sh
cargo install lsp-touchstone
lsp-touchstone --output table check check-server   --record-file server.ndjson   --open-file src/main.rs --language-id rust   --server-command-args rust-analyzer
```

Or score an LSP client configured to launch `lsp-touchstone server run-server`:

```console
$ lsp-touchstone --output table check check-client --record-file client.ndjson --client-command-args opencode debug lsp document-symbols "file://$PWD/sample.tch"
client: 2 errors, 3 warnings in 1 session (record: client.ndjson)

| Code                              | Severity                                      | Count | First message                                                                                                   |
|-----------------------------------|-----------------------------------------------|-------|-----------------------------------------------------------------------------------------------------------------|
| jsonrpc/request-never-answered    | error                                         | 1     | workspace/configuration (id 3) got no response before the session ended                                         |
| lifecycle/shutdown-not-sent       | warning                                       | 1     | the session ended before the client sent shutdown                                                               |
| types/unknown-property            | warning                                       | 2     | /params/capabilities/textDocument/synchronization/didOpen: the specification defines no property "didOpen" here |
| capability/server-did-not-declare | error for requests, warning for notifications | 1     | the server declared neither documentSymbolProvider nor a dynamic registration of textDocument/documentSymbol    |
```

Exit code is `0` when no specification error is found and `254` when the tested side violates the spec.

## Modes

| Mode | Command | What it tests |
|---|---|---|
| Strict client | `client start-web-ui` | Drive any language server from a local web UI with live frame inspection and findings |
| Checking proxy | `proxy run-proxy` | Sit between a real editor and language server, checking every frame in both directions |
| Strict server | `server run-server` | Exercise an editor's client implementation (progress, dynamic registration, `workspace/applyEdit`, position encodings) |
| CI scoring | `check check-client`, `check check-server`, `check check-record` | Run a full session or replay a `.ndjson` record and emit a rule-by-rule conformance report |
| Scoreboard | `scoreboard` | Aggregate dated JSON check reports into Markdown, static HTML, and JSON comparison tables |

## What It Checks

All modes share one validation engine built directly from the official LSP `metaModel.json` ([spec/](spec/)), with position encodings, progress state machine, and range replacement proved in Lean 4 via [leanfran](https://github.com/conao3/lean-leanfran):

- Framing and JSON-RPC 2.0 envelope rules (`Content-Length`, headers, request/response pairing)
- Lifecycle ordering (`initialize`, `initialized`, `shutdown`, `exit`, and clean stream teardown)
- Parameter and result types validated at runtime against the embedded LSP 3.18.0 meta model
- Bidirectional capability declarations, dynamic registrations, and semantic token delta reconstruction
- Document synchronization and negotiated UTF-8 / UTF-16 / UTF-32 position bounds
- Request cancellation and work-done progress tokens

## Install

```sh
# crates.io
cargo install lsp-touchstone

# Nix flakes
nix run github:conao3/rust-lsp-touchstone -- help
```

GitHub Action support is included (`conao3/rust-lsp-touchstone@master`); see [docs/usage.md](docs/usage.md#github-action).

## Documentation

- [Usage, Scoreboards, and CI](docs/usage.md): strict client/proxy/server details, semantic token checks, scoreboard generation, GitHub Action inputs, GraphQL web UI auth, limits, exit codes, and release workflow.
- [Rules](docs/rules.md): complete catalog of error and warning codes.
- [Editors](docs/editors.md): setup and conformance findings for Eglot, `lsp-mode`, Neovim, Helix, and VS Code.
- [Agents](docs/agents.md): setup and conformance findings for opencode and Claude Code.

## Development

```console
$ nix develop --command make check
$ nix develop --command make audit
$ nix build
```

## License

Apache-2.0. `spec/metaModel.json` comes from [microsoft/vscode-languageserver-node](https://github.com/microsoft/vscode-languageserver-node) (MIT).
