{
  # Forge's TypeScript/JavaScript starter: the toolchain and a pre-built node_modules for analyst
  # apps and dashboards (Vite + React + TypeScript, ECharts, CSV/Excel, dates, zod, jose for JWTs,
  # vitest). Everything here is fixed by flake.lock and package-lock.json.
  #
  # How it is used:
  #   - A trusted builder (outside any agent sandbox) runs `nix build .#cache` and pushes the
  #     result, and this flake's inputs, to the lab's Attic cache (see ../../attic/push.sh).
  #   - Forge's sandbox has Attic as its only substituter and no internet. `nix develop` there gets
  #     everything from the cache; anything not cached fails instead of being fetched.
  #   - A project copies package.json/package-lock.json from here and links ./node_modules to the
  #     cached one (the dev shell does this), so `npm run dev|build|test` work offline.
  description = "Forge TS/JS starter: node toolchain + cached node_modules for analyst apps";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in {
      packages = forAll (pkgs:
        let
          nodejs = pkgs.nodejs_22;

          # node_modules built from package-lock.json: every package is a pinned, hash-checked
          # download (fetched by the trusted builder, then served from Attic). No install scripts
          # run (`npmFlags` below), which is npm's main supply-chain risk.
          # npmRoot is only the two npm files, not the whole directory: a project that copies them
          # next to its own sources gets the same node_modules (and the same store path, so it comes
          # from the cache) whatever else the directory holds.
          node_modules = pkgs.importNpmLock.buildNodeModules {
            npmRoot = nixpkgs.lib.fileset.toSource {
              root = ./.;
              fileset = nixpkgs.lib.fileset.unions [ ./package.json ./package-lock.json ];
            };
            inherit nodejs;
            derivationArgs = {
              npmFlags = [ "--ignore-scripts" ];
            };
          };

          # The tools a Forge session needs for this kind of work.
          tools = [
            nodejs
            pkgs.typescript
            pkgs.jq
            pkgs.git
          ];
        in {
          inherit node_modules;

          # One thing to build and push: the starter's node_modules plus the tools, so a single
          # `attic push` caches the whole closure.
          cache = pkgs.symlinkJoin {
            name = "forge-ts-starter-cache";
            paths = tools ++ [ node_modules ];
          };

          default = self.packages.${pkgs.system}.cache;
        });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = [ pkgs.nodejs_22 pkgs.typescript pkgs.jq pkgs.git ];
          # Use the cached node_modules instead of running `npm install` (which would need the
          # internet). It's read-only; adding a package means updating package-lock.json here and
          # pushing again, or going through the npm proxy (approval card), not installing in place.
          shellHook = ''
            if [ ! -e node_modules ]; then
              ln -s ${self.packages.${pkgs.system}.node_modules}/node_modules node_modules
            fi
            export NPM_CONFIG_IGNORE_SCRIPTS=true
            export NPM_CONFIG_AUDIT=false
            export NPM_CONFIG_FUND=false
          '';
        };
      });

      # Projects start from a template, not a copy of this directory: the template's flake
      # re-exports this flake's devShells and packages, so a project's own package.json (name,
      # version, scripts) never changes a cached derivation. `forge-new-app <name>` uses it.
      templates.ts-app = {
        path = ./templates/ts-app;
        description = "Vite + React + TypeScript app on the starter's cached toolchain and node_modules";
        welcomeText = ''
          Build and test (offline, from the lab's cache):
            nix develop --command sh -c 'npm run build && npm test'
          Never run npm install. Dependencies must stay the starter's: check with forge-check-deps.
        '';
      };
      templates.default = self.templates.ts-app;
    };
}
