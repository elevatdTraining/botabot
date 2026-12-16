{
  # A Forge project made from the starter's `ts-app` template
  # (`nix flake new <dir> -t path:/opt/forge/ts-starter#ts-app`, or `forge-new-app <name>`).
  #
  # The toolchain and node_modules are the starter's, re-exported as they are: the same
  # derivations the lab's cache holds, so `nix develop` comes from the cache offline. This
  # project's own package.json (its name, version, scripts) isn't an input to any of them, so it
  # can change freely. Its dependencies must stay the starter's (`forge-check-deps`).
  description = "A Forge TS/JS app on the starter's cached toolchain and node_modules";

  inputs.starter.url = "path:/opt/forge/ts-starter";

  outputs = { self, starter }: {
    devShells = starter.devShells;
    packages = starter.packages;
  };
}
