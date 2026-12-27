# Script names are shared with the other repos of this stack. They avoid `test` and `fmt`,
# which lose to the shell builtin and coreutils.
# `devenv shell` gives Rust (rust-toolchain.toml) and the scripts below.
# `devenv test` runs the full local check.
{ pkgs, ... }:

{
  languages.rust = {
    enable = true;
    toolchainFile = ./rust-toolchain.toml;
  };

  packages = [ pkgs.git ];

  scripts = {
    format = {
      description = "Format all Rust code";
      exec = ''cd "$DEVENV_ROOT" && cargo fmt --all'';
    };
    format-check = {
      description = "Fail when Rust code is not formatted";
      exec = ''cd "$DEVENV_ROOT" && cargo fmt --all --check'';
    };
    lint = {
      description = "Run clippy";
      exec = ''cd "$DEVENV_ROOT" && cargo clippy --workspace --all-targets -- -D warnings'';
    };
    build = {
      description = "Build the crates and the wasm examples";
      exec = ''
        set -euo pipefail
        cd "$DEVENV_ROOT"
        cargo build
        # The same command as build.command in each example's .wash/config.yaml.
        cargo build -p wasmcloud-http-hello -p otel-wasi-wasmcloud-nats-echo-example --target wasm32-wasip2 --release
      '';
    };
    tests = {
      description = "Test the crates";
      exec = ''cd "$DEVENV_ROOT" && cargo test --locked'';
    };
    check = {
      description = "Format check, lint, build and test everything";
      exec = ''
        set -euo pipefail
        format-check
        lint
        build
        tests
      '';
    };
  };

  enterTest = "check";
}
