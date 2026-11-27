{
  description = "Keep a Mac or Linux computer awake";

  nixConfig = {
    extra-substituters = [ "https://nix-community.cachix.org" ];
    extra-trusted-public-keys = [
      "nix-community.cachix.org-1:mB9FSh9qf2dCimDSUo8Zy7bkq5CX+/rkCWyvRCYg3Fs="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    crane.url = "github:ipetkov/crane";

    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      fenix,
      treefmt-nix,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      forEachSystem = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: nixpkgs.legacyPackages.${system};

      combineFor =
        components: pkgs:
        let
          fenixPkgs = fenix.packages.${pkgs.stdenv.hostPlatform.system};
        in
        fenixPkgs.combine (components fenixPkgs.stable);

      toolchainFor = combineFor (stable: [
        stable.minimalToolchain
        stable.clippy
      ]);

      devToolchainFor = combineFor (stable: [
        stable.minimalToolchain
        stable.clippy
        stable.rustfmt
        stable.rust-analyzer
        stable.rust-src
      ]);

      treefmtFor =
        system:
        let
          pkgs = pkgsFor system;
        in
        treefmt-nix.lib.evalModule pkgs {
          projectRootFile = "flake.nix";
          settings.global.excludes = [ "LICENSE" ];
          programs = {
            nixfmt.enable = true;
            oxfmt.enable = true;
            rustfmt = {
              enable = true;
              package = devToolchainFor pkgs;
            };
            shellcheck.enable = true;
            shfmt.enable = true;
            taplo.enable = true;
          };
        };

      craneFor =
        system:
        let
          pkgs = pkgsFor system;
          craneLib = (crane.mkLib pkgs).overrideToolchain toolchainFor;
          common = {
            src = craneLib.cleanCargoSource ./.;
            strictDeps = true;
          };
          cargoArtifacts = craneLib.buildDepsOnly common;
          withDeps = attrs: common // { inherit cargoArtifacts; } // attrs;
        in
        {
          package = craneLib.buildPackage (withDeps {
            doCheck = false;
            nativeBuildInputs = [
              pkgs.help2man
              pkgs.installShellFiles
            ];
            postInstall = ''
              help2man --no-info --name "keep the computer awake" $out/bin/awake > awake.1
              installManPage awake.1
            '';
            meta = {
              description = "Keep a Mac or Linux computer awake, even with the lid closed";
              homepage = "https://github.com/haoxiangliew/awake";
              license = pkgs.lib.licenses.asl20;
              platforms = pkgs.lib.platforms.linux ++ pkgs.lib.platforms.darwin;
              mainProgram = "awake";
            };
          });

          checks = {
            clippy = craneLib.cargoClippy (withDeps {
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            });
            test = craneLib.cargoTest (withDeps { });
            doc = craneLib.cargoDoc (withDeps {
              cargoDocExtraArgs = "--no-deps --document-private-items";
              RUSTDOCFLAGS = "--deny warnings";
            });
          };
        };

      crates = forEachSystem craneFor;
    in
    {
      packages = forEachSystem (system: {
        default = crates.${system}.package;
      });

      checks = forEachSystem (
        system:
        crates.${system}.checks
        // {
          inherit (crates.${system}) package;
          formatting = (treefmtFor system).config.build.check self;
        }
      );

      formatter = forEachSystem (system: (treefmtFor system).config.build.wrapper);

      devShells = forEachSystem (
        system:
        let
          pkgs = pkgsFor system;

          languages = (pkgs.formats.toml { }).generate "languages.toml" {
            language = [
              {
                name = "nix";
                auto-format = true;
                language-servers = [ "nixd" ];
              }
              {
                name = "toml";
                auto-format = true;
              }
            ];

            language-server = {
              nixd.config.nixd.nixpkgs.expr = "import ${nixpkgs} { }";
              rust-analyzer.config.check.command = "clippy";
            };
          };
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              # rust
              (devToolchainFor pkgs)
              cargo-deny
              cargo-shear

              # bash
              bash-language-server
              shellcheck
              shfmt

              # nix
              nixd
              nixfmt

              # markdown
              marksman

              # toml
              taplo

              # scripts
              fd
              git
              ripgrep
            ];

            # Replace only a missing file or a link into the Nix store, never a project's own config.
            shellHook = ''
              config=.helix/languages.toml
              if [[ ! -e $config && ! -L $config ]] || [[ $(readlink "$config") == /nix/store/* ]]; then
                mkdir -p .helix
                ln -sf ${languages} "$config"
              fi
            '';
          };
        }
      );
    };
}
