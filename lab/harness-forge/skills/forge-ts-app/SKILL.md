---
name: forge-ts-app
description: Use when starting, building or testing a TypeScript/JavaScript app, dashboard or web UI (React, Vite, charts, CSV/Excel parsing) in this sandbox, or when one needs a new npm package.
---

# TS/JS apps in Forge's sandbox

This sandbox has no internet. Nix and npm packages come only from the lab's cache, which holds one
toolchain (Node 22, TypeScript) and one set of packages (`/opt/forge/ts-starter/package.json`):
React 19, Vite, ECharts (+ echarts-for-react), papaparse, xlsx, date-fns, zod, jose, vitest.

## Start a project

```sh
forge-new-app <name>          # lowercase letters, digits, - . _
cd /data/workspace/<name>
```

It makes a Vite + React + TypeScript app with its own package name, a sample module and a vitest
test. Never copy the starter's files by hand, and never edit `flake.nix`: it reuses the starter's
cached toolchain and node_modules, and changing it makes Nix try to build things it can't fetch.

## Build and test

```sh
nix develop --command sh -c 'npm run build && npm test'
```

The first run in a session takes a minute or two (it loads from the cache). `node_modules` is a
read-only link to the cached packages.

## What you may change

- **Freely:** the package's `name`, `version`, `description`, `scripts`, and all source, config
  and HTML files.
- **Dependencies:** only ones the cache holds, with the same version spec. Removing one is fine.
  Check after any change: `forge-check-deps` (exit 0 means fine).

## When a package isn't in the cache

Never run `npm install`, `npm ci` or `npx` for a package that isn't there, never download
packages another way, and never vendor a library's source to get around this. Stop and tell the
person which package (and why it's needed). Adding it means updating the starter and pushing it to
the lab's cache, which only the lab's admin can do. Offer what you can build with the packages
that are there.
