// What binary.json says about a release: made from the archives' .sha256 files, and checked at the commit that a
// release's tag points to. Needs node, which the runners and the tests have.
//
//   node scripts/pin.js render <version> <dist dir> <old binary.json>   prints the new binary.json
//   node scripts/pin.js check <version> [directory]                      fails unless the directory pins <version>
"use strict";
const { readFileSync, readdirSync } = require("node:fs");
const { join } = require("node:path");

const TARGETS = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin"];
const SHA256 = /^[0-9a-f]{64}$/;

function render(version, dist, old) {
  const pin = JSON.parse(readFileSync(old, "utf8"));
  const files = readdirSync(dist);
  pin.version = version;
  pin.sha256 = {};
  for (const target of TARGETS) {
    const name = `ci-setup-${target}-v${version}.tar.gz.sha256`;
    if (!files.includes(name)) throw new Error(`${dist} has no ${name}`);
    const [hash, file] = readFileSync(join(dist, name), "utf8").trim().split(/\s+/);
    if (!SHA256.test(hash) || file !== name.replace(/\.sha256$/, "")) throw new Error(`${name} is not a checksum of its archive`);
    pin.sha256[target] = hash;
  }
  return `${JSON.stringify(pin, null, 2)}\n`;
}

function check(version, dir) {
  const pin = JSON.parse(readFileSync(join(dir, "binary.json"), "utf8"));
  if (pin.version !== version) throw new Error(`binary.json pins ${pin.version}, not ${version}`);
  for (const target of TARGETS) {
    if (!SHA256.test(pin.sha256?.[target] ?? "")) throw new Error(`binary.json has no SHA-256 for ${target} at ${version}`);
  }
}

try {
  const [command, version, ...rest] = process.argv.slice(2);
  if (!version) throw new Error("usage: pin.js render|check <version> ...");
  if (command === "render" && rest.length === 2) process.stdout.write(render(version, rest[0], rest[1]));
  else if (command === "check" && rest.length <= 1) check(version, rest[0] ?? ".");
  else throw new Error("usage: pin.js render <version> <dist> <binary.json> | check <version> [directory]");
} catch (error) {
  console.error(`::error::${error.message}`);
  process.exitCode = 1;
}
