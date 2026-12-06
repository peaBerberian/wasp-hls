/**
 * Filesystem helpers shared by build, watch and generation scripts.
 */

import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  rmSync,
  statSync,
} from "fs";
import { readFile, writeFile } from "fs/promises";
import { dirname, join } from "path";

/**
 * Write `content` to `path` only if the file is missing or differs.
 *
 * Rewriting identical content would still update the file's modification
 * time, which makes cargo recompile and file watchers fire.
 * @param {string} path
 * @param {string} content
 */
export async function writeFileIfChanged(path, content) {
  let current;
  try {
    current = await readFile(path, "utf8");
  } catch (error) {
    if (/** @type {NodeJS.ErrnoException} */ (error)?.code !== "ENOENT") {
      throw error;
    }
  }
  if (current !== content) {
    await writeFile(path, content);
  }
}

/**
 * @param {string} source
 * @param {string} destination
 */
export function copyRecursive(source, destination) {
  const sourceStat = statSync(source);
  if (sourceStat.isDirectory()) {
    mkdirSync(destination, { recursive: true });
    for (const entry of readdirSync(source, { withFileTypes: true })) {
      copyRecursive(join(source, entry.name), join(destination, entry.name));
    }
    return;
  }
  mkdirSync(dirname(destination), { recursive: true });
  copyFileSync(source, destination);
}

/**
 * @param {string} buildDir
 * @param {{ preserveDemoBundle: boolean }} options
 */
export function cleanBuildDirectory(buildDir, { preserveDemoBundle }) {
  const keep = new Set([
    "README.md",
    "favicon.png",
    "index.html",
    "logo-white.png",
    "style.css",
  ]);
  if (preserveDemoBundle) {
    keep.add("demo.js");
  }
  if (!existsSync(buildDir)) {
    return;
  }
  for (const entry of readdirSync(buildDir)) {
    if (keep.has(entry)) {
      continue;
    }
    rmSync(join(buildDir, entry), { force: true, recursive: true });
  }
}
