{
  description = "A strict LSP client, server and checking proxy for testing Language Server Protocol implementations";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    treefmt-nix.url = "github:numtide/treefmt-nix";
    leanfran.url = "github:conao3/lean-leanfran";
    leanfran.inputs.nixpkgs.follows = "nixpkgs";
    leankeel = {
      url = "github:conao3/rust-leankeel";
      inputs.leanfran.follows = "leanfran";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{ flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
      ];

      imports = [ inputs.treefmt-nix.flakeModule ];

      perSystem =
        {
          config,
          pkgs,
          inputs',
          system,
          ...
        }:
        let
          checkTools =
            (with pkgs; [
              cargo
              clippy
              gnumake
              jq
              lean4
              rust-analyzer
              rustc
              rustfmt
            ])
            ++ [
              inputs'.leanfran.packages.leanfran
              inputs'.leanfran.packages.cargo-leanfran
            ];
        in
        {
          packages.default = pkgs.rustPlatform.buildRustPackage {
            pname = "lsp-touchstone";
            version = "0.1.1";
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                ./.leanfran/rust/cache
                ./Cargo.lock
                ./Cargo.toml
                ./build.rs
                ./docs/rules.md
                ./leanfran.manifest.json
                ./schema.graphql
                ./spec
                ./src
                ./tests/agents/sample.tch
                ./tests/fixtures
                (pkgs.lib.fileset.fileFilter (file: file.hasExt "rs") ./tests)
                ./ui
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            meta = {
              description = "A strict LSP client, server and checking proxy for testing Language Server Protocol implementations";
              homepage = "https://github.com/conao3/rust-lsp-touchstone";
              license = pkgs.lib.licenses.asl20;
              mainProgram = "lsp-touchstone";
              platforms = pkgs.lib.platforms.unix;
            };
          };

          devShells.default = pkgs.mkShell {
            packages = checkTools ++ [
              (inputs.leankeel.packages.${system}.default.overrideAttrs { doCheck = false; })
            ];
          };

          # `make audit` does not call leankeel.
          devShells.audit = pkgs.mkShell { packages = checkTools; };

          # The crate builds from the committed cache without Lean.
          devShells.build = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              rustc
            ];
          };

          devShells.editors = pkgs.mkShell {
            inputsFrom = [ config.devShells.build ];
            packages = with pkgs; [
              (emacs-nox.pkgs.withPackages (epkgs: [ epkgs.lsp-mode ]))
              gnumake
              helix
              jq
              neovim
              nodejs
              rust-analyzer
              tmux
              vscodium
              xvfb-run
            ];
          };

          treefmt.programs = {
            nixfmt.enable = true;
            rustfmt.enable = true;
          };
        };
    };
}
