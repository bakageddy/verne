{
  description = "verne: a fast, low-memory analyzer for JVM heap dumps (HPROF)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # The Rust toolchain rust-toolchain.toml pins, which nixpkgs may not carry.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAll =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );
      version = (nixpkgs.lib.importTOML ./Cargo.toml).workspace.package.version;

      # What the desktop app links (xcb, xkbcommon) and what it loads when it starts (Vulkan,
      # Wayland, fontconfig).
      guiLibs =
        pkgs: with pkgs; [
          libxkbcommon
          libxcb
          libx11
          wayland
          fontconfig
          freetype
          vulkan-loader
        ];

      build =
        pkgs: crate: extra:
        let
          toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          platform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
          base = {
            pname = crate;
            inherit version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              crate
            ];
            # zstd-sys, which Arrow pulls in, links the system zstd and finds it with pkg-config.
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.zstd ];
            # The tests run in CI, with the fixtures they need.
            doCheck = false;
            meta = {
              homepage = "https://github.com/bakageddy/verne";
              license = with pkgs.lib.licenses; [
                mit
                asl20
              ];
            };
          };
        in
        # A package's own input lists and meta are added to the ones above, not put in their place.
        platform.buildRustPackage (
          base
          // extra
          // {
            nativeBuildInputs = base.nativeBuildInputs ++ extra.nativeBuildInputs or [ ];
            buildInputs = base.buildInputs ++ extra.buildInputs or [ ];
            meta = base.meta // extra.meta or { };
          }
        );
    in
    {
      packages = forAll (
        pkgs:
        {
          # The command line, with SQL.
          verne = build pkgs "verne-cli" { meta.mainProgram = "verne"; };
          default = self.packages.${pkgs.system}.verne;
        }
        # The desktop app, on Linux: GPUI's macOS build needs Xcode's Metal compiler, which a
        # Nix build cannot reach.
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          verne-app = build pkgs "verne-app" {
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.makeWrapper
            ];
            buildInputs = guiLibs pkgs;
            postInstall = ''
              install -Dm644 packaging/verne-app.desktop \
                $out/share/applications/com.github.bakageddy.verne.desktop
              install -Dm644 packaging/verne.svg \
                $out/share/icons/hicolor/scalable/apps/com.github.bakageddy.verne.svg
            '';
            postFixup = ''
              wrapProgram $out/bin/verne-app \
                --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath (guiLibs pkgs)} \
                --set-default MALLOC_ARENA_MAX 2
            '';
            meta.mainProgram = "verne-app";
          };
        }
      );

      # `nix develop`: the pinned toolchain, just, and the libraries the desktop app needs.
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = [
            (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
            pkgs.just
            pkgs.pkg-config
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (guiLibs pkgs);
          LD_LIBRARY_PATH = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux (
            pkgs.lib.makeLibraryPath (guiLibs pkgs)
          );
        };
      });
    };
}
