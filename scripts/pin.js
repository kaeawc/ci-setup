// What binary.json says about a release: made from the archives' .sha256 files, and checked against them at the
// commit that a release's tag points to. Needs node, which the runners and the tests have. No network: the
// workflow's API answers come in as files, so the logic is tested without GitHub.
//
//   node scripts/pin.js render <version> <dist dir> <old binary.json>   prints the new binary.json
//   node scripts/pin.js check <version> <directory> <dist dir>          fails unless the directory's binary.json
//                                                                       pins <version> and the archives' checksums
//   node scripts/pin.js tag <version> <matching-refs.json>              prints the commit of tag v<version>, or nothing
//   node scripts/pin.js same <version> <matching-refs.json> <commit>   fails if tag v<version> exists on another commit
//   node scripts/pin.js reuse <version> <dist dir> <release sha> <commit.json> <tree.json> <old binary.json>
//                                                                       fails unless that commit may be reused as the tag's:
//                                                                       its tree is the release commit's with only binary.json
//                                                                       replaced (<tree.json> is the release commit's root tree)
"use strict";
const { createHash } = require("node:crypto");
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

const gitHash = (kind, body) => createHash("sha1").update(Buffer.concat([Buffer.from(`${kind} ${body.length}\0`), body])).digest("hex");

/** The SHA of a git tree object with these entries (the API's `tree` array: mode, path, sha), as git computes it. */
function treeSha(entries) {
  // Git sorts names as if a directory's ended in "/".
  const key = (entry) => Buffer.from(entry.type === "tree" ? `${entry.path}/` : entry.path);
  const body = [...entries]
    .sort((a, b) => Buffer.compare(key(a), key(b)))
    .map((entry) => Buffer.concat([Buffer.from(`${entry.mode.replace(/^0+/, "")} ${entry.path}\0`), Buffer.from(entry.sha, "hex")]));
  return gitHash("tree", Buffer.concat(body));
}

/** The tree of the pinning commit of a release commit: its root tree with only binary.json replaced. */
function expectedTree(version, dist, treeFile, old) {
  const root = readJson(treeFile);
  if (root.truncated || !Array.isArray(root.tree)) throw new Error("the release commit's tree is incomplete");
  const blob = gitHash("blob", Buffer.from(render(version, dist, old)));
  let found = false;
  const entries = root.tree.map((entry) => {
    if (entry.path !== "binary.json") return entry;
    found = true;
    return { ...entry, sha: blob };
  });
  if (!found) throw new Error("the release commit has no binary.json");
  return treeSha(entries);
}

/** A tag that already exists is reused only if it is the pinning commit of this release commit and these archives. */
function reuse(version, dist, release, commitFile, treeFile, old) {
  const commit = readJson(commitFile);
  const parents = (commit.parents ?? []).map((parent) => parent.sha);
  if (parents.length !== 1 || parents[0] !== release) {
    throw new Error(`tag v${version} is on ${commit.sha}, whose parents are [${parents}], not the release commit ${release}`);
  }
  const expected = expectedTree(version, dist, treeFile, old);
  if (commit.tree?.sha !== expected) {
    throw new Error(`tag v${version} is on ${commit.sha}, whose tree is ${commit.tree?.sha}, not ${expected}: the release commit's with only binary.json pinning these archives`);
  }
}

/** A tag that exists already has to be on the pinning commit this run made. */
function same(version, refs, commit) {
  const tagged = tag(version, refs);
  if (tagged && tagged !== commit) throw new Error(`tag v${version} is on ${tagged}, not on this run's pinning commit ${commit}`);
}

try {
  const [command, version, ...rest] = process.argv.slice(2);
  if (!version) throw new Error("usage: pin.js render|check|tag|same|reuse <version> ...");
  if (command === "render" && rest.length === 2) process.stdout.write(render(version, rest[0], rest[1]));
  else if (command === "check" && rest.length === 2) check(version, join(rest[0], "binary.json"), rest[1]);
  else if (command === "tag" && rest.length === 1) process.stdout.write(tag(version, rest[0]));
  else if (command === "same" && rest.length === 2) same(version, rest[0], rest[1]);
  else if (command === "reuse" && rest.length === 5) reuse(version, ...rest);
  else throw new Error("usage: pin.js render|check|tag|same|reuse <version> ...");
} catch (error) {
  console.error(`::error::${error.message}`);
  process.exitCode = 1;
}
