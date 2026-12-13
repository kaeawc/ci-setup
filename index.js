// GitHub gives the cache service's address and token to actions, not to `run:` steps. This is the action:
// it gets the ci-setup binary that binary.json pins, checks it, and runs it with this environment.
"use strict";
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const { existsSync, mkdtempSync, readFileSync } = require("node:fs");
const { join } = require("node:path");
const pin = require("./binary.json");

const TARGETS = {
  "linux-x64": "x86_64-unknown-linux-musl",
  "linux-arm64": "aarch64-unknown-linux-musl",
  "darwin-arm64": "aarch64-apple-darwin",
};
const OPTIONS = ["sha", "fetch-depth", "toolchain-prefix", "toolchain-path", "deps-prefix", "deps-path"];

async function download(url) {
  for (let tries = 1; ; tries++) {
    try {
      const response = await fetch(url, { signal: AbortSignal.timeout(30_000) });
      if (!response.ok) throw new Error(`the server answered ${response.status}`);
      return Buffer.from(await response.arrayBuffer());
    } catch (error) {
      if (tries === 3) throw new Error(`${url}: ${error.message}`);
      await new Promise((done) => setTimeout(done, 500 * tries));
    }
  }
}

async function install() {
  const target = TARGETS[`${process.platform}-${process.arch}`];
  if (!target) throw new Error(`no binary for ${process.platform} on ${process.arch}`);
  const expected = pin.sha256[target];
  if (!expected) throw new Error(`binary.json pins no release for ${target}`);
  const name = `ci-setup-${target}-v${pin.version}.tar.gz`;
  const archive = await download(`${pin.releases}/v${pin.version}/${name}`);
  const actual = createHash("sha256").update(archive).digest("hex");
  if (actual !== expected) throw new Error(`${name} has SHA-256 ${actual}, not the pinned ${expected}`);
  const dir = mkdtempSync(join(process.env.RUNNER_TEMP, "ci-setup-"));
  const tar = spawnSync("tar", ["-xzf", "-", "-C", dir], { input: archive, encoding: "utf8" });
  if (tar.status !== 0) throw new Error(`tar: ${tar.error?.message ?? tar.stderr}`);
  return join(dir, "ci-setup");
}

/** A release's binary is pinned one commit after its tag, so the tag's own commit still runs the one before. */
function warnBeforeThePin() {
  const manifest = join(__dirname, "Cargo.toml");
  const version = existsSync(manifest) && /^version = "(.+)"$/m.exec(readFileSync(manifest, "utf8"))?.[1];
  if (version && version !== pin.version) {
    const instead = `pin the commit that the tag action/v${version} points to`;
    console.log(`::warning title=ci-setup::this commit is ${version}, but still runs ${pin.version}: ${instead}`);
  }
}

async function main() {
  warnBeforeThePin();
  const input = (name) => (process.env[`INPUT_${name.toUpperCase()}`] ?? "").trim();
  const args = OPTIONS.filter(input).map((name) => `--${name}=${input(name)}`);
  for (const part of input("skip").split(/[\s,]+/).filter(Boolean)) args.push(`--skip=${part}`);
  // Until binary.json pins a newer one, this file runs 0.1.0, which doesn't know the option and always fails.
  if (pin.version !== "0.1.0" && input("cache-failure")) args.push(`--cache-failure=${input("cache-failure")}`);
  const env = { ...process.env, GITHUB_TOKEN: input("token") };
  delete env.INPUT_TOKEN;
  const run = spawnSync(await install(), args, { env, stdio: "inherit" });
  if (run.error) throw run.error;
  if (run.status !== 0) {
    console.log(`::error title=ci-setup::exit code ${run.status ?? run.signal}; the log above says why`);
    process.exitCode = run.status ?? 1;
  }
}

main().catch((error) => {
  console.log(`::error title=ci-setup::${error.message}`);
  process.exitCode = 1;
});
