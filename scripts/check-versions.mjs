// Checks that the app version is the same in Cargo.toml (workspace),
// package.json and src-tauri/tauri.conf.json. With a tag argument (v1.2.3),
// the version must also match the tag. No dependencies; run with Node.
import { readFileSync } from "node:fs";

const root = new URL("../", import.meta.url);
const read = (path) => readFileSync(new URL(path, root), "utf8");

const cargo = read("Cargo.toml");
const section = cargo.match(/\[workspace\.package\]([\s\S]*?)(?:\n\[|$)/);
const cargoVersion = section?.[1].match(/^version\s*=\s*"([^"]+)"/m)?.[1];

const versions = {
  "Cargo.toml [workspace.package]": cargoVersion,
  "package.json": JSON.parse(read("package.json")).version,
  "src-tauri/tauri.conf.json": JSON.parse(read("src-tauri/tauri.conf.json")).version,
};

const tag = process.argv[2];
if (tag) {
  versions[`tag ${tag}`] = tag.replace(/^v/, "");
}

for (const [file, version] of Object.entries(versions)) {
  console.log(`${file}: ${version ?? "(not found)"}`);
}

const unique = new Set(Object.values(versions));
if (unique.size !== 1 || unique.has(undefined)) {
  console.error("Version mismatch.");
  process.exit(1);
}
console.log("OK: all versions match.");
