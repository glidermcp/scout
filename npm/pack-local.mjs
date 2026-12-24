#!/usr/bin/env node
// Dev helper: build the host-platform scout binary and `npm pack` the full
// six-package set into an output directory — the wrapper, the host platform
// package with the real binary, and the other four platform packages as
// metadata-only stubs. The stubs exist so the wrapper's exact-pinned
// optionalDependencies can all resolve locally (nothing is on the registry in
// a dev run); os/cpu keeps them from ever installing on this host. Only the
// release workflow packs platform packages with real binaries for every
// platform.
//
//   node pack-local.mjs [outDir]   # default: <scout>/target/npm-pack

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const scoutRoot = path.join(here, '..');
const outDir = path.resolve(process.argv[2] ?? path.join(scoutRoot, 'target', 'npm-pack'));

const PLATFORM_KEYS = ['linux-x64', 'linux-arm64', 'darwin-x64', 'darwin-arm64', 'win32-x64'];
const hostKey = `${process.platform}-${process.arch}`;
if (!PLATFORM_KEYS.includes(hostKey)) {
  console.error(`No platform package for this host: ${hostKey}`);
  process.exit(1);
}

const run = (command, args, cwd) => {
  console.log(`> ${command} ${args.join(' ')}`);
  execFileSync(command, args, { cwd, stdio: 'inherit', shell: process.platform === 'win32' });
};

run('cargo', ['build', '--release', '-p', 'scout-server'], scoutRoot);

const binaryName = process.platform === 'win32' ? 'scout.exe' : 'scout';
const cargoMetadata = JSON.parse(execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], { cwd: scoutRoot, encoding: 'utf8' }));
const binaryPath = path.join(cargoMetadata.target_directory, 'release', binaryName);

run('node', ['assemble.mjs', 'scout'], here);
run('node', ['assemble.mjs', `scout-${hostKey}`, binaryPath], here);
for (const key of PLATFORM_KEYS.filter((key) => key !== hostKey)) {
  // Stub: LICENSE only, no binary (npm pack tolerates missing `files` entries).
  fs.copyFileSync(path.join(scoutRoot, 'LICENSE'), path.join(here, `scout-${key}`, 'LICENSE'));
}

fs.mkdirSync(outDir, { recursive: true });
for (const packageDir of ['scout', ...PLATFORM_KEYS.map((key) => `scout-${key}`)]) {
  run('npm', ['pack', '--pack-destination', outDir], path.join(here, packageDir));
}
console.log(`packed wrapper + ${PLATFORM_KEYS.length} platform packages into ${outDir}`);
