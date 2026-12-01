# SlackLogger 開発シェル（NixOS 機・Mac 共通）
#
# 注意: この内容は nix で評価・ビルドしていない（作成環境に nix が無いため手書き）。
#   - 初回は `nix flake lock` が必要。flake.lock は未作成（生成は利用者の操作）。
#   - flake は Git に追跡されたファイルしか見ない。内容を確認してから `git add flake.nix` すること
#     （git add は本作業では行っていない）。
#   - 初回の評価エラーは、`nix develop` の出力をそのまま確認して修正すること。
#
# 版の方針（flake.lock で最終的に固定される）:
#   - nixpkgs: nixos-26.11（NixOS 機の版に合わせる）
#   - rust-overlay: 最新の master を nixpkgs に follows。Rust の版は rust-toolchain.toml（1.98.1）を読む
#   - Node: 22（deploy/cloudflare/package.json の engines ">=22.0.0" に合わせる。web-ui 用の専用 package.json は無い）
#   - Python: 3.12
#   - PostgreSQL: 17（psql クライアントのため。サーバーは devShell では起動しない）
#
# 秘密値・環境変数・トークンは設定しない。shellHook は表示のみ。
{
  description = "SlackLogger development shell (NixOS / Mac)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      systems = [ "x86_64-linux" "aarch64-darwin" ];
      forAllSystems = f:
        nixpkgs.lib.genAttrs systems (system:
          f (import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          }));
    in
    {
      devShells = forAllSystems (pkgs:
        let
          # rust-toolchain.toml の channel（1.98.1）と components（rustfmt, clippy）を読む
          rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        in
        {
          default = pkgs.mkShell {
            nativeBuildInputs = [
              pkgs.pkg-config
            ];

            # Cargo.lock に openssl-sys は無い（reqwest は rustls）。念のため openssl を入れる
            buildInputs = [
              pkgs.openssl
            ];

            packages = [
              rustToolchain
              pkgs.nodejs_22
              pkgs.python312
              pkgs.postgresql_17
              pkgs.ripgrep
              pkgs.jq
              pkgs.tmux
              pkgs.gitleaks
              pkgs.git
              pkgs.openssh
            ];

            shellHook = ''
              echo "SlackLogger 開発シェル: $(rustc --version 2>/dev/null) / node $(node --version 2>/dev/null) / python $(python3 --version 2>/dev/null)"
            '';
          };
        });
    };
}
