{
  description = "Botabot: a GPUI desktop app for managing a fleet of Claude Code sessions";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, rust-overlay, crane }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f (import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      }));

      # The lab's cluster and infra tools (lab/, infra/tailnet), in both dev shells.
      labTools = pkgs: with pkgs; [ kind kubectl kubernetes-helm opentofu curl gettext cargo-lambda zig awscli2 ];

      rustToolchain = pkgs: pkgs.rust-bin.stable.latest.default.override {
        extensions = [ "rust-src" "rust-analyzer" "clippy" ];
        targets = [ "x86_64-pc-windows-gnu" "aarch64-unknown-linux-gnu" ];
      };

      # Shared source filter: Rust sources plus gpui-free assets.
      src = pkgs: pkgs.lib.cleanSourceWith {
        src = ./.;
        filter = path: type:
          (crane.mkLib pkgs).filterCargoSources path type
          # build.rs embeds the icon into Windows builds.
          || builtins.match ".*/assets(/.*)?" path != null;
      };

      # Libraries gpui needs on Linux. Most are dlopen()ed at runtime, so they
      # also go on the wrapped binary's LD_LIBRARY_PATH.
      linuxRuntimeLibs = pkgs: with pkgs; [
        wayland
        libxkbcommon
        vulkan-loader
        fontconfig
        freetype
        libX11
        libxcb
        libXcursor
        libXrandr
        libXi
      ];

      # node_modules for the Agent SDK sidecar, straight from package-lock.json.
      sidecar = pkgs: pkgs.stdenvNoCC.mkDerivation {
        pname = "botabot-sdk-bridge";
        version = "0.1.0";
        src = ./sidecar;
        nativeBuildInputs = [ pkgs.importNpmLock.linkNodeModulesHook ];
        npmDeps = pkgs.importNpmLock.buildNodeModules {
          npmRoot = ./sidecar;
          nodejs = pkgs.nodejs_22;
        };
        installPhase = ''
          mkdir -p $out/share/botabot/sidecar
          cp sdk-bridge.mjs package.json $out/share/botabot/sidecar/
          cp -rL node_modules $out/share/botabot/sidecar/node_modules
        '';
      };

      nativePackage = pkgs:
        let
          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
          inherit (pkgs) lib stdenv;
          common = {
            src = src pkgs;
            strictDeps = true;
            nativeBuildInputs = with pkgs; [ pkg-config cmake makeWrapper ]
              ++ lib.optionals stdenv.hostPlatform.isDarwin [ rustPlatform.bindgenHook ];
            buildInputs = lib.optionals stdenv.hostPlatform.isLinux (linuxRuntimeLibs pkgs)
              ++ lib.optionals stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk_15 ];
            cargoExtraArgs = lib.optionalString stdenv.hostPlatform.isDarwin "--features runtime-shaders";
          };
          cargoArtifacts = craneLib.buildDepsOnly common;
          bridge = sidecar pkgs;
        in
        craneLib.buildPackage (common // {
          inherit cargoArtifacts;
          doCheck = true;
          postInstall = ''
            mkdir -p $out/share
            ln -s ${bridge}/share/botabot $out/share/botabot
            wrapProgram $out/bin/botabot \
              --set-default BOTABOT_NODE ${pkgs.nodejs_22}/bin/node \
              --set-default BOTABOT_SDK_BRIDGE ${bridge}/share/botabot/sidecar/sdk-bridge.mjs \
              ${lib.optionalString stdenv.hostPlatform.isLinux
                "--prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath (linuxRuntimeLibs pkgs)}"}
          '' + lib.optionalString stdenv.hostPlatform.isDarwin ''
            app=$out/Applications/Botabot.app/Contents
            mkdir -p $app/MacOS $app/Resources
            ln -s $out/bin/botabot $app/MacOS/Botabot
            cp ${./assets/icon.icns} $app/Resources/icon.icns
            cat > $app/Info.plist <<PLIST
            <?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0"><dict>
              <key>CFBundleName</key><string>Botabot</string>
              <key>CFBundleIdentifier</key><string>dev.botabot.Botabot</string>
              <key>CFBundleExecutable</key><string>Botabot</string>
              <key>CFBundlePackageType</key><string>APPL</string>
              <key>CFBundleIconFile</key><string>icon</string>
              <key>CFBundleShortVersionString</key><string>0.1.0</string>
              <key>NSHighResolutionCapable</key><true/>
              <key>LSMinimumSystemVersion</key><string>11.0</string>
            </dict></plist>
            PLIST
          '';
          meta.mainProgram = "botabot";
        });

      # Cross-compile a Windows .exe from Linux with mingw-w64.
      windowsPackage = pkgs:
        let
          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
          mingw = pkgs.pkgsCross.mingw-msvcrt-x86_64;
          cc = mingw.stdenv.cc;
          args = {
            src = src pkgs;
            strictDeps = true;
            doCheck = false;
            CARGO_BUILD_TARGET = "x86_64-pc-windows-gnu";
            CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "${cc}/bin/${cc.targetPrefix}cc";
            CC_x86_64_pc_windows_gnu = "${cc}/bin/${cc.targetPrefix}cc";
            AR_x86_64_pc_windows_gnu = "${cc}/bin/${cc.targetPrefix}ar";
            # Host-side build scripts and proc-macros still need a native compiler.
            depsBuildBuild = [ cc ];
            nativeBuildInputs = [ pkgs.pkg-config pkgs.cmake ];
            # Only the Windows link needs winpthreads; keep it off the host linker's path.
            CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS = "-L native=${mingw.windows.pthreads}/lib";
          };
          cargoArtifacts = craneLib.buildDepsOnly args;
        in
        craneLib.buildPackage (args // {
          inherit cargoArtifacts;
          postInstall = ''
            mkdir -p $out/sidecar
            cp ${./sidecar/sdk-bridge.mjs} $out/sidecar/sdk-bridge.mjs
            cp ${./sidecar/package.json} $out/sidecar/package.json
            cp ${./sidecar/package-lock.json} $out/sidecar/package-lock.json
          '';
        });
    in
    {
      packages = forAllSystems (pkgs:
        { default = nativePackage pkgs; }
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          windows = windowsPackage pkgs;
        });

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.default}/bin/botabot";
          meta.description = "Botabot fleet manager";
        };
      });

      devShells = forAllSystems (pkgs:
        let inherit (pkgs) lib stdenv; in
        {
          default = pkgs.mkShell {
            # git from nix: macOS's /usr/bin/git is an xcrun shim, and nix's xcrun (first on
            # PATH in this shell) can't find it ("tool 'git' not found").
            packages = with pkgs; [ (rustToolchain pkgs) pkg-config cmake nodejs_22 cargo-watch azure-cli gh jq git ]
              ++ labTools pkgs
              ++ lib.optionals stdenv.hostPlatform.isLinux (linuxRuntimeLibs pkgs)
              ++ lib.optionals stdenv.hostPlatform.isDarwin [ rustPlatform.bindgenHook ];
            # The SDK goes in buildInputs, not packages: as a native input it set only the
            # *_FOR_BUILD variables (15.x) while the host kept stdenv's default (14.x), and
            # clang refuses the mix ("Multiple conflicting values defined for DEVELOPER_DIR").
            buildInputs = lib.optionals stdenv.hostPlatform.isDarwin [ pkgs.apple-sdk_15 ];
            LD_LIBRARY_PATH = lib.optionalString stdenv.hostPlatform.isLinux
              (lib.makeLibraryPath (linuxRuntimeLibs pkgs));
            shellHook = ''
              echo "botabot dev shell: cargo run | (cd sidecar && npm ci) for the Agent SDK backend"
            '';
          };

          # Lab tools only (the default shell has them too); see lab/README.md.
          lab = pkgs.mkShell {
            packages = with pkgs; [ azure-cli jq git ] ++ labTools pkgs;
            shellHook = ''
              echo "botabot lab shell: kubectl --context anvil-lab, kagent at https://botabot.snowy-geological.ts.net (see lab/README.md)"
            '';
          };
        });
    };
}
