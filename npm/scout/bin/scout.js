#!/usr/bin/env node
'use strict';

// Thin launcher for the scout native binary. npm is the delivery channel, not
// a runtime dependency: this shim only resolves the platform binary shipped by
// the matching @glidermcp/scout-<platform>-<arch> optional dependency and
// hands the process over to it. No postinstall, no download, no fallback
// implementation.

const { spawn } = require('child_process');

const PLATFORM_PACKAGES = {
  'linux-x64': '@glidermcp/scout-linux-x64',
  'linux-arm64': '@glidermcp/scout-linux-arm64',
  'darwin-x64': '@glidermcp/scout-darwin-x64',
  'darwin-arm64': '@glidermcp/scout-darwin-arm64',
  'win32-x64': '@glidermcp/scout-win32-x64',
};

function fail(message) {
  process.stderr.write(`scout: ${message}\n`);
  process.exit(1);
}

function resolveBinary() {
  const override = process.env.SCOUT_BINARY_PATH;
  if (override) {
    return override;
  }

  const key = `${process.platform}-${process.arch}`;
  const packageName = PLATFORM_PACKAGES[key];
  if (!packageName) {
    fail(
      `no prebuilt binary for ${key}. Supported platforms: ` +
        `${Object.keys(PLATFORM_PACKAGES).join(', ')}. ` +
        'Set SCOUT_BINARY_PATH to a locally built scout binary to override.',
    );
  }

  const binaryName = process.platform === 'win32' ? 'scout.exe' : 'scout';
  try {
    return require.resolve(`${packageName}/bin/${binaryName}`);
  } catch {
    fail(
      `the platform package ${packageName} is not installed for ${key}. ` +
        'This usually means the package manager skipped optional dependencies: ' +
        'a lockfile generated on another platform can omit this platform\'s entry ' +
        '(the npm optional-dependencies pitfall). Remove node_modules and the ' +
        'lockfile, reinstall, or run npx with a fresh cache. ' +
        'Set SCOUT_BINARY_PATH to a locally built scout binary to override.',
    );
  }
}

const child = spawn(resolveBinary(), process.argv.slice(2), {
  stdio: 'inherit',
});

// Forward termination signals so Ctrl+C / kill reach the native process; the
// shim then mirrors however the child actually exited.
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    child.kill(signal);
  });
}

child.on('error', (error) => {
  fail(`failed to start the scout binary: ${error.message}`);
});

child.on('exit', (code, signal) => {
  if (signal) {
    // Restore the default disposition before re-raising: the forwarding
    // handlers above would otherwise swallow the self-signal and let the
    // shim drain to exit 0, masking a killed scout in scripts and CI. The
    // exitCode is the fallback where the self-signal does not terminate the
    // process (Windows signal emulation).
    process.removeAllListeners(signal);
    process.exitCode = 1;
    process.kill(process.pid, signal);
    return;
  }
  process.exit(code ?? 1);
});
