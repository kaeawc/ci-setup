// What binary.json says about a release: made from the archives' .sha256 files, and checked against them at the
// commit that a release's tag points to. Needs node, which the runners and the tests have. No network: the
// workflow's API answers come in as files, so the logic is tested without GitHub.
//
//   node scripts/pin.js render <version> <dist dir> <old binary.json>   prints the new binary.json
//   node scripts/pin.js check <version> <directory> <dist dir>          fails unless the directory's binary.json
//                                                                       pins <version> and the archives' checksums
//   node scripts/pin.js tag <version> <matching-refs.json>              prints the commit of tag v<version>, or nothing
//   node scripts/pin.js reuse <version> <dist dir> <release sha> <commit.json> <binary.json>
//                                                                       fails unless that commit may be reused as the tag's
"use strict";
const { readFileSync, readdirSync } = require("node:fs");
const { join } = require("node:path");

const TARGETS = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin"];
const SHA256 = /^[0-9a-f]{64}$/;
const SHA1 = /^[0-9a-f]{40}$/;

const readJson = (path) => JSON.parse(readFileSync(path, "utf8"));

/** The three archives' checksums, from their .sha256 files. */
function archives(version, dist) {
  const files = readdirSync(dist);
  const hashes = {};
  for (const target of TARGETS) {
    const name = `ci-setup-${target}-v${version}.tar.gz.sha256`;
    if (!files.includes(name)) throw new Error(`${dist} has no ${name}`);
    const [hash, file] = readFileSync(join(dist, name), "utf8").trim().split(/\s+/);
    if (!SHA256.test(hash) || file !== name.replace(/\.sha256$/, "")) throw new Error(`${name} is not a checksum of its archive`);
    hashes[target] = hash;
  }
  return hashes;
}

function render(version, dist, old) {
  const pin = readJson(old);
  pin.version = version;
  pin.sha256 = archives(version, dist);
  return `${JSON.stringify(pin, null, 2)}\n`;
}

function check(version, file, dist) {
  const pin = readJson(file);
  if (pin.version !== version) throw new Error(`binary.json pins ${pin.version}, not ${version}`);
  const built = archives(version, dist);
  for (const target of TARGETS) {
    if (!SHA256.test(pin.sha256?.[target] ?? "")) throw new Error(`binary.json has no SHA-256 for ${target} at ${version}`);
    if (pin.sha256[target] !== built[target]) throw new Error(`binary.json's SHA-256 for ${target} is not the built archive's`);
  }
}

/** The commit a `git/matching-refs/tags/v<version>` answer names for exactly that tag. */
function tag(version, refs) {
  const ref = readJson(refs).find((entry) => entry.ref === `refs/tags/v${version}`);
  if (!ref) return "";
  // An annotated tag would make the tag object, not its commit, the thing to verify: we only create lightweight ones.
  if (ref.object?.type !== "commit" || !SHA1.test(ref.object.sha)) throw new Error(`tag v${version} is not a lightweight tag of a commit`);
  return ref.object.sha;
}

/** A tag that already exists is reused only if it is the pinning commit of this release commit and these archives. */
function reuse(version, dist, release, commitFile, binary) {
  const commit = readJson(commitFile);
  const parents = (commit.parents ?? []).map((parent) => parent.sha);
  if (parents.length !== 1 || parents[0] !== release) {
    throw new Error(`tag v${version} is on ${commit.sha}, whose parents are [${parents}], not the release commit ${release}`);
  }
  check(version, binary, dist);
}

try {
  const [command, version, ...rest] = process.argv.slice(2);
  if (!version) throw new Error("usage: pin.js render|check|tag|reuse <version> ...");
  if (command === "render" && rest.length === 2) process.stdout.write(render(version, rest[0], rest[1]));
  else if (command === "check" && rest.length === 2) check(version, join(rest[0], "binary.json"), rest[1]);
  else if (command === "tag" && rest.length === 1) process.stdout.write(tag(version, rest[0]));
  else if (command === "reuse" && rest.length === 4) reuse(version, ...rest);
  else throw new Error("usage: pin.js render|check|tag|reuse <version> ...");
} catch (error) {
  console.error(`::error::${error.message}`);
  process.exitCode = 1;
}
