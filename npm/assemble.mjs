#!/usr/bin/env node
// Assemble one npm package directory for publishing.
//
//   node assemble.mjs scout                          # wrapper: copy LICENSE only
//   node assemble.mjs scout-<platform> <binaryPath>  # platform: copy binary + LICENSE
//
// The binary copy sets mode 0755 explicitly: actions/upload-artifact drops the
// executable bit, and `npm pack` preserves file modes into the tarball, so
// this chmod is what makes the published binary runnable.

import fs from 'node:fs';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const licenseSource = path.join(here, '..', 'LICENSE');

const [packageDirName, binaryPath] = process.argv.slice(2);
if (!packageDirName) {
  console.error('Usage: node assemble.mjs <package-dir> [binary-path]');
  process.exit(1);
}

const packageDir = path.join(here, packageDirName);
if (!fs.existsSync(path.join(packageDir, 'package.json'))) {
  console.error(`Not a package directory: ${packageDir}`);
  process.exit(1);
}

fs.copyFileSync(licenseSource, path.join(packageDir, 'LICENSE'));

if (packageDirName === 'scout') {
  if (binaryPath) {
    console.error('The wrapper package takes no binary.');
    process.exit(1);
  }
  console.log(`assembled ${packageDirName} (LICENSE)`);
  process.exit(0);
}

if (!binaryPath || !fs.existsSync(binaryPath)) {
  console.error(`Platform package ${packageDirName} needs an existing binary path; got: ${binaryPath}`);
  process.exit(1);
}

const binaryName = packageDirName.startsWith('scout-win32') ? 'scout.exe' : 'scout';
const binDir = path.join(packageDir, 'bin');
fs.mkdirSync(binDir, { recursive: true });
const target = path.join(binDir, binaryName);
fs.copyFileSync(binaryPath, target);
fs.chmodSync(target, 0o755);
console.log(`assembled ${packageDirName} (${binaryName} from ${binaryPath})`);
