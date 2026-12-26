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
  <a href="#install">Install</a> |
  <a href="#usage">Usage</a> |
  <a href="docs/rules.md">Rules</a> |
  <a href="docs/editors.md">Editors</a> |
  <a href="docs/agents.md">Agents</a> |
  <a href="#development">Development</a>
</p>

# lsp-touchstone

An editor that never answers a request, a server that returns positions in the wrong encoding: LSP
mistakes like these surface as a hang or a misplaced edit, far from the message that broke the
specification, and only with the counterpart that happens to be strict. lsp-touchstone plays that
strict counterpart and names the message and the rule.

One command scores a client that starts `lsp-touchstone server run-server` as its language server:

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

That is opencode 1.19.6 with the configuration in [tests/agents/](tests/agents/); the exit code is
254. `check check-server` scores a language server the same way.

The name comes from a touchstone, a stone used to test the purity of gold, reflecting its role
as a strict reference for checking LSP implementations.

| Mode | Command | What it tests |
|---|---|---|
| Strict client | `client start-web-ui` | A language server. You drive it from a web UI: send requests, notifications and raw frames, open files, and watch each message and finding live. |
| Checking proxy | `proxy run-proxy` | An editor and a language server together. The proxy sits between them and checks each message on the way. |
| Scoreboard | `scoreboard` | Compare dated JSON reports from servers and agent harnesses in Markdown, static HTML and JSON. |
| Scoring | `check check-client`, `check check-server`, `check check-record` | A client or a language server in one command, for CI: it runs the session against the strict counterpart and reports each rule, with an exit code and a record that can be scored again. |
| Strict server | `server run-server` | An editor. The server drives it through the server-to-client side of the protocol: progress, dynamic registration, configuration, the negotiated position encoding, each completion item shape and `workspace/applyEdit`. It then checks that the edit the editor applied matches what its next `didChange` produces. |

## What it checks

The three modes share one set of checks, listed with their rules in [docs/rules.md](docs/rules.md):

- framing and JSON-RPC
- the lifecycle around `initialize`, `initialized` and `shutdown`
- params and results against the specification's meta model
- capabilities in both directions
- document synchronization and the positions the server returns
- cancellation and progress

A finding is an error when the specification forbids the behavior, and a warning when the
specification allows more than one reading.

The types and capability bindings come from the specification's `metaModel.json`
([spec/](spec/)). lsp-touchstone embeds the file and interprets it at run time in place
of hand-written types. Lean proves three parts correct through
[leanfran](https://github.com/conao3/lean-leanfran): the position encodings, the progress state machine
and the replacement of a changed range.

## Install

```sh
cargo install lsp-touchstone
```

You can also run or build the CLI with Nix.

```console
$ nix run github:conao3/rust-lsp-touchstone -- help
$ nix build github:conao3/rust-lsp-touchstone
```

`nix build` puts the executable at `result/bin/lsp-touchstone`.

## Usage

### The strict client

```console
$ lsp-touchstone client start-web-ui --port 4317 --record-file session.ndjson
{"Url":"http://127.0.0.1:4317/?token=9f2c..."}
```

Open the URL, enter the command of a language server (`rust-analyzer`) and press Start. You can
send requests, notifications or raw frames from templates or by hand, and open files with
`didOpen`. The page shows the messages in both directions, the server's stderr and the findings on
each message as they happen. Selecting a request highlights its response. The client answers
requests from the server (`workspace/configuration`, `window/workDoneProgress/create` and others)
on its own unless you turn auto-respond off.

### The checking proxy

Give an editor this command as its language server:

```console
$ lsp-touchstone proxy run-proxy --web-ui-port 4318 --record-file session.ndjson --server-command-args rust-analyzer
```

The proxy starts the real server, forwards each frame in both directions and checks each message.
It forwards the content of a frame unchanged, with a fresh `Content-Length` header. With
`--web-ui-port` it prints the URL of a watch-only web UI to stderr.

Findings on frames the proxy can still forward do not change the language server's exit status.
The proxy exits with 254 when it cannot recover the framing (for example, when length headers
disagree), or 255 on transport I/O failure. A server ended by a signal gives 128 plus the signal. A
server's own exit code passes through, 254 included; only a framing violation also prints
`lsp-touchstone: the framing from ... cannot be read further` to stderr. Once a stream closes or
the server exits, the proxy gives the remaining transport five seconds to finish, or
`--shutdown-grace-seconds`. If it does not finish, the proxy
reports a timeout and stops the child. For a conformance score, run `check check-record` on the
proxy's record.

The proxy keeps no message in memory beyond those its checks still need. With `--web-ui-port` it
keeps the newest 20,000 messages, up to 64 MiB of content, for the page. The record file gets every
message.

### The strict server

```console
$ lsp-touchstone server run-server --web-ui-port 4319 --record-file session.ndjson
```

Use it as the language server of any file type. The server exercises a feature only when the
editor declared the capability for it. Its code actions run commands that send
`workspace/applyEdit`.

[docs/editors.md](docs/editors.md) has the configuration for eglot, lsp-mode, Neovim, Helix and
VS Code, and what each of them did.

### Scoring a client or a server

```console
$ lsp-touchstone --output table check check-client --record-file client.ndjson --client-command-args opencode debug lsp document-symbols file:///work/sample.tch
$ lsp-touchstone --output table check check-server --record-file server.ndjson --open-file src/main.rs --language-id rust --server-command-args rust-analyzer
$ lsp-touchstone --output table check check-record --record-file client.ndjson
```

`check-client` runs a client that is configured to start `lsp-touchstone server run-server` as
its language server, waits for it to exit and scores every session the strict server recorded. The
strict server finds the record file through the `LSP_TOUCHSTONE_RECORD_FILE` environment variable,
so the client's configuration needs no path. The client's standard output goes to stderr. With
`--probe-undeclared-requests` the strict server also sends `window/workDoneProgress/create`,
`client/registerCapability` and `workspace/configuration` to a client that did not declare them,
to see whether the client answers every request (`LSP_TOUCHSTONE_PROBE_UNDECLARED_REQUESTS`
carries the switch to the server, and `--no-probe-undeclared-requests` on the server overrides it).
A client still running after `--timeout-seconds` (120) is ended and the sessions so far are scored;
the report then has `"TimedOut": true`, and the exit code is 255 unless a finding makes it 254.
`check-server` drives a language server with the strict client: `initialize`, `didOpen` of each
`--open-file`, `documentSymbol` and `hover` when the server declares them, `shutdown` and `exit`.
`check-record` scores a record written by any mode; `--target client|server|both` (`both`)
chooses the side whose findings count.

Each finding is about one side: the sender of the message, the receiver of a request that was
never answered, and for the end of a session the side that ended it. `check-client` counts the
client's findings and `check-server` the server's; the strict counterpart's findings stay in the
report as `CounterpartFindings` (the probes above give the strict server errors of its own).

When a session ends, the record gets a `SessionEnd` line with the side that ended it: the client
by closing the stream or ending the server's process, or the server by exiting on its own. A
client that ends the session without `shutdown` or `exit` gets `lifecycle/shutdown-not-sent` or
`lifecycle/exit-not-sent`; a server that exits before `exit` gets
`lifecycle/server-exited-without-exit`. Each session in the record is replayed through the checks
and ended by that side, so a session whose recording process was killed (by the client) still
gets the findings that only its end decides. The report lists every rule of
[docs/rules.md](docs/rules.md) with its count and an outcome: `violated` (an error), `warned` or
`no-finding`. A rule with no finding may not have been exercised. The exit code is 254 when the
side under test has an error.

[docs/agents.md](docs/agents.md) has the configuration for opencode and Claude Code, and what each
of them did.

### Semantic token checks

When the server advertises `semanticTokensProvider.full.delta`, `check check-server` requests
full tokens for each opened file. Given a result ID, it inserts a leading newline in memory
when the server supports full or incremental changes. It then requests
`textDocument/semanticTokens/full/delta` with that ID and checks the result against a fresh
`textDocument/semanticTokens/full`. The file on disk stays unchanged.

The monitor keeps the latest token array per open document. It applies edits at integer
offsets in that array, accepts a full replacement, and compares data independently of result
IDs. A document change or semantic token refresh cancels a pending comparison. The same
checks run during replay. Null results, requests with partial result tokens and edits against
an unavailable base cannot be compared.

The start and end of each token in a full or reconstructed result are checked against the open
document in the negotiated position encoding. This finds a server that counts lengths in
another encoding even when its delta and full responses agree.

### Public scoreboard

Save the default JSON output of any `check` command as `YYYY-MM-DD-NAME.json`. Use a
distinct name for each server, harness or configuration on a given date. For example,

```console
$ lsp-touchstone check check-server --record-file server.ndjson --open-file src/main.rs --language-id rust --server-command-args rust-analyzer > 2026-01-02-rust-analyzer.json
$ lsp-touchstone check check-record --record-file agent.ndjson --target client > 2026-01-02-agent.json
$ lsp-touchstone scoreboard --output-dir public 2026-01-02-*.json
```

The command writes `scoreboard.md`, `scoreboard.html` and `scoreboard.json` to `public`, with
rows in filename order. The HTML page has no scripts or external files.
Duplicate filenames and invalid dates are errors. Each row passes when the scored side
has zero errors and the run did not time out. Warnings and command exit codes are
informational. A failed row still produces a successful scoreboard build.

Each capability column groups rules by the area before the slash in their code. Its score
counts rules without violations over all listed rules in that area. A missing area is
`n/a`. These scores measure reported violations. They cannot establish feature coverage
because unexercised rules can have no findings.

Every format includes the artifact name, record path, command arguments and exit code. Markdown
and HTML also list the arguments that score the record again with `check check-record`.
Review arguments and paths for private information before publishing.

### GitHub Action

```yaml
- uses: conao3/rust-lsp-touchstone@master
  with:
    mode: server
    command: |
      rust-analyzer
    open-files: src/main.rs
    language-id: rust
```

The action builds lsp-touchstone with Nix, runs `check check-client` (`mode: client`) or
`check check-server` (`mode: server`), writes the table to the job summary and annotates each
finding. `command` takes one argument per line. Inputs: `record-file`
(`lsp-touchstone.ndjson`), `open-files`, `language-id`, `probe-undeclared-requests` (`false`,
`mode: client` only), `timeout-seconds`, `fail-on-error` (`true`), `install-nix` (`true`) and
`version`, which downloads the binary of that release in place of the Nix build. Outputs: `errors`, `warnings`, `record-file` and `report-file` (the JSON report).
[.github/workflows/action.yml](.github/workflows/action.yml) runs it on the strict server and on
opencode.

### The web UI

The page talks to a GraphQL API at `/api/graphql` ([schema.graphql](schema.graphql)).
Subscriptions use the `graphql-transport-ws` protocol. The API starts any command, so whoever can
use it can do what you can. The server therefore listens on 127.0.0.1 only, refuses requests whose
`Host` or `Origin` is not its own, and needs the token in the URL it prints, which is new for each
start: `Authorization: Bearer <token>` for queries and mutations, `{"token": "<token>"}` as the
`connection_init` payload for subscriptions. Treat the URL as a password. `openFile` opens files
inside the working directory only. `--record-file` appends each message as one JSON line.

### Recorded streams

```console
$ lsp-touchstone framing check-frames --input-file recorded-stream.bin
$ lsp-touchstone --output table framing check-frames --input-file /dev/stdin < recorded-stream.bin
```

`check-frames` reads one direction of a recorded stream and reports the findings of each frame.
A frame that cannot be read ends the report: `Fatal` has the reason and `FindingsBeforeFatal` what
was found in that frame before.
`--input-file` also takes the `file://<path>` form. `--output` takes `json` (default), `text` or
`table`.

### Limits

A header line has at most 16 KiB, a header part at most 64 fields, and the content of a frame at
most 256 MiB. `--max-content-bytes` (or `LSP_TOUCHSTONE_MAX_CONTENT_BYTES`) changes the last one in
every mode. A frame over a limit ends the stream with an error of its own
([docs/rules.md](docs/rules.md#framing)). A line of a server's stderr over 64 KiB is logged in
parts.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | No error found |
| 252 | Usage error |
| 254 | The input violates the specification |
| 255 | Any other failure, a client stopped at its timeout included |

## Development

After editing a `lean!` block, run `nix develop --command make sync`
(`leanfran --lang rust sync`) and stage `.leanfran/rust/cache/` and `leanfran.manifest.json`.
Cargo builds from the committed Rust cache without Lean. Both `make check` and `make audit`
regenerate the local Lake workspace.

CI runs `make check` and `nix build` on Linux and macOS, and `make check-ui` on Linux. The Audit
workflow runs `make audit` weekly and when a proof changes, and the Editors workflow runs
`make check-editors` on demand. After Lake builds the proofs with `--wfail`,
[Leankeel](https://github.com/conao3/rust-leankeel) checks `.leanfran/rust/workspace/LeanRustGen/Embed`
using [leankeel.toml](leankeel.toml). It rejects `sorry`, custom axioms, dependencies on
nonstandard axioms, unsafe declarations, external declarations and `implemented_by`.

```console
$ nix develop --command make check
$ nix develop --command make audit
$ nix build
$ nix run . -- help
```

`make check` runs treefmt, clippy, the Lean proofs, generated-code
consistency checks and `cargo test`. `make audit` builds the `audit/` Lake package, which uses
[leanassay](https://github.com/conao3/lean-leanassay) to check that the theorems reject broken
implementations of every generated function called from Rust, with warnings treated as errors; run it after
changing one of these functions or its theorems.
`make check-ui` drives the web UI in Chromium ([tests/ui/](tests/ui/)).
`make check-editors` runs eglot, lsp-mode, Neovim, Helix and VS Code (VSCodium) in the `editors` dev shell, against the strict
server and against rust-analyzer behind the proxy, and prints the findings of each session.

## Release

Once crates.io Trusted Publishing is configured for `release.yml`, maintainers can
publish a patch release from `master` with GitHub CLI.

```sh
gh workflow run release.yml --repo conao3/rust-lsp-touchstone --ref master -f version_bump=patch
```

Use `minor` or `major` for larger version bumps. The workflow updates Cargo and Nix, builds the
Nix package and checks its version, pushes the commit and annotated tag together, publishes the
crate and creates a GitHub Release with binaries for Linux (x86-64) and macOS (arm64).

## License

Apache-2.0. `spec/metaModel.json` comes from
[microsoft/vscode-languageserver-node](https://github.com/microsoft/vscode-languageserver-node)
under the MIT License.
