/**
 * Watch-mode helpers for rebuilding the demo and its runtime dependencies.
 */

import { spawn } from "child_process";
import { readdirSync, watch } from "fs";
import { dirname, join } from "path";
import { cleanBuildDirectory } from "../utils/fs.mjs";
import { npmExecCommand } from "../utils/exec.mjs";
import {
  buildWasm,
  buildWorker,
  buildDemoBundle,
  generateWasmAbi,
} from "./build.mjs";

/**
 * `roots` are directories watched with all their subdirectories, and their
 * events go through `filter`, which accepts every path when omitted.
 * `files` are exact paths, watched through their parent directory only, and
 * their events always trigger `onChange`.
 * All paths are relative to the repository root.
 * @typedef {{
 *   roots?: string[];
 *   files?: string[];
 *   filter?: (path: string) => boolean;
 *   onChange: () => void;
 * }} TreeWatchConfig
 */

/**
 * @param {string} root
 * @param {{ release: boolean }} options
 */
export async function watchDemo(root, { release }) {
  await generateWasmAbi(root);
  cleanBuildDirectory(join(root, "build"), { preserveDemoBundle: true });
  await buildWasm(root, { release, skipGenerate: true });
  await buildWorker(root, { release });

  const esbuild = npmExecCommand("esbuild", [
    "demo/src/index.tsx",
    "--bundle",
    "--outfile=build/demo.js",
    "--tsconfig=demo/tsconfig.json",
    ...(release ? ["--minify"] : []),
    "--watch",
  ]);
  const demoWatcher = spawn(esbuild.command, esbuild.args, {
    cwd: root,
    stdio: "inherit",
  });

  let buildQueue = Promise.resolve();
  /**
   * @param {string} label
   * @param {() => Promise<void>} task
   */
  const enqueue = (label, task) => {
    buildQueue = buildQueue
      .then(async () => {
        console.log(`[watch] rebuilding ${label}...`);
        await task();
        console.log(`[watch] rebuilt ${label}`);
      })
      .catch((error) => {
        console.error(
          `[watch] ${label} rebuild failed: ${error instanceof Error ? error.message : String(error)}`,
        );
      });
  };

  const watchTree = createTreeWatcher(root, [
    {
      roots: ["src/rs-core", "src/wasm/abi", "scripts"],
      files: ["Cargo.toml", "Cargo.lock"],
      filter: (path) =>
        (path.includes("src/rs-core/") &&
          !path.endsWith("src/rs-core/bindings/abi_types.rs") &&
          !path.endsWith("src/rs-core/bindings/js_functions/raw_wasm.rs") &&
          !path.endsWith("src/rs-core/bindings/js_functions/raw_host.rs")) ||
        path === "src/wasm/abi/wasm-functions.jsonc" ||
        path === "src/wasm/abi/wasm-enums.json" ||
        path.endsWith("scripts/generate_wasm_abi_enums.mjs") ||
        path.endsWith("scripts/generate_wasm_abi_bindings.mjs") ||
        path.endsWith("scripts/check_wasm_abi.mjs") ||
        path.endsWith("scripts/wasm-strip.js"),
      onChange: () =>
        enqueue("wasm and worker", async () => {
          await buildWasm(root, { release });
          await buildWorker(root, { release });
        }),
    },
    {
      roots: ["src/ts-worker", "src/ts-transmux", "src/ts-common", "src/wasm"],
      filter: (path) =>
        !path.startsWith("src/wasm/abi/") &&
        path !== "src/wasm/wasp_hls_bg.wasm" &&
        path !== "src/ts-common/generatedWasmEnums.ts" &&
        path !== "src/wasm/js/generatedTypes.ts",
      onChange: () => enqueue("worker", () => buildWorker(root, { release })),
    },
    {
      files: [
        "demo/tsconfig.json",
        "src/ts-main/tsconfig.json",
        "src/ts-worker/tsconfig.json",
        "src/tsconfig.base.json",
      ],
      onChange: () =>
        enqueue("demo, worker, and main-thread config consumers", async () => {
          await buildWorker(root, { release });
          await buildDemoBundle(root, { release });
        }),
    },
  ]);

  const closeAll = () => {
    watchTree.close();
    demoWatcher.kill("SIGTERM");
  };
  process.on("SIGINT", closeAll);
  process.on("SIGTERM", closeAll);

  await /** @type {Promise<void>} */ (
    new Promise((resolve, reject) => {
      demoWatcher.on("error", reject);
      demoWatcher.on("exit", (code, signal) => {
        process.off("SIGINT", closeAll);
        process.off("SIGTERM", closeAll);
        watchTree.close();
        if (signal === "SIGTERM" || signal === "SIGINT" || code === 0) {
          resolve();
        } else {
          reject(
            new Error(`esbuild watch exited with ${signal ?? `code ${code}`}.`),
          );
        }
      });
    })
  );
}

/**
 * @param {string} root
 * @param {TreeWatchConfig[]} configs
 */
function createTreeWatcher(root, configs) {
  /** @type {Map<string, import("fs").FSWatcher>} */
  const watchers = new Map();
  /** @type {Map<string, ReturnType<typeof setTimeout>>} */
  const refreshTimers = new Map();
  /** @type {Map<TreeWatchConfig, ReturnType<typeof setTimeout>>} */
  const triggerTimers = new Map();

  /** @param {string} watchRoot @param {string} dir */
  const watcherKey = (watchRoot, dir) => `${watchRoot}\n${dir}`;

  /** @param {string} watchRoot */
  const refreshRoot = (watchRoot) => {
    const absoluteRoot = join(root, watchRoot);
    const nextDirectories = new Set(listDirectories(absoluteRoot));

    for (const [key, handle] of watchers) {
      const separatorIndex = key.indexOf("\n");
      const keyWatchRoot = key.slice(0, separatorIndex);
      const dir = key.slice(separatorIndex + 1);
      if (keyWatchRoot !== watchRoot) {
        continue;
      }
      if (!nextDirectories.has(dir)) {
        handle.close();
        watchers.delete(key);
      }
    }

    for (const dir of nextDirectories) {
      const key = watcherKey(watchRoot, dir);
      if (watchers.has(key)) continue;
      const handle = watchDirectory(dir, (filename) => {
        scheduleRefresh(watchRoot);
        if (filename === null) {
          return;
        }
        const relativePath = relativeFromRoot(root, join(dir, filename));
        for (const config of configs) {
          if (
            (config.roots ?? []).includes(watchRoot) &&
            (config.filter?.(relativePath) ?? true)
          ) {
            scheduleTrigger(config, relativePath);
          }
        }
      });
      // The directory was removed after being listed. Its parent's watcher
      // schedules a new refresh if it comes back.
      if (handle === null) {
        continue;
      }
      watchers.set(key, handle);
    }
  };

  /** @param {string} watchRoot */
  const scheduleRefresh = (watchRoot) => {
    clearTimeout(refreshTimers.get(watchRoot));
    refreshTimers.set(
      watchRoot,
      setTimeout(() => {
        refreshTimers.delete(watchRoot);
        refreshRoot(watchRoot);
      }, 100),
    );
  };

  /**
   * @param {TreeWatchConfig} config
   * @param {string} changedPath
   */
  const scheduleTrigger = (config, changedPath) => {
    clearTimeout(triggerTimers.get(config));
    triggerTimers.set(
      config,
      setTimeout(() => {
        triggerTimers.delete(config);
        console.log(`[watch] change detected in ${changedPath}`);
        config.onChange();
      }, 120),
    );
  };

  for (const config of configs) {
    for (const watchRoot of config.roots ?? []) {
      refreshRoot(watchRoot);
    }
  }

  /** @type {import("fs").FSWatcher[]} */
  const fileDirectoryWatchers = [];
  const fileDirectories = new Set(
    configs.flatMap((config) => (config.files ?? []).map((f) => dirname(f))),
  );
  for (const dir of fileDirectories) {
    const absoluteDir = join(root, dir);
    const handle = watchDirectory(absoluteDir, (filename) => {
      if (filename === null) {
        return;
      }
      const relativePath = relativeFromRoot(root, join(absoluteDir, filename));
      for (const config of configs) {
        if (config.files?.includes(relativePath)) {
          scheduleTrigger(config, relativePath);
        }
      }
    });
    if (handle === null) {
      console.warn(`[watch] not watching files in missing directory ${dir}`);
    } else {
      fileDirectoryWatchers.push(handle);
    }
  }

  return {
    close() {
      for (const timer of refreshTimers.values()) clearTimeout(timer);
      for (const timer of triggerTimers.values()) clearTimeout(timer);
      for (const handle of watchers.values()) handle.close();
      for (const handle of fileDirectoryWatchers) handle.close();
    },
  };
}

/**
 * @param {string} root
 * @returns {string[]}
 */
function listDirectories(root) {
  let entries;
  try {
    entries = readdirSync(root, { withFileTypes: true });
  } catch (error) {
    // The directory may be missing, or removed while we list its parent.
    if (isMissingDirectoryError(error)) return [];
    throw error;
  }
  const directories = [root];
  for (const entry of entries) {
    if (entry.isDirectory()) {
      directories.push(...listDirectories(join(root, entry.name)));
    }
  }
  return directories;
}

/**
 * Watch a single directory, without its subdirectories.
 * Returns `null` if the directory does not exist (anymore).
 * @param {string} dir
 * @param {(filename: string | null) => void} onEvent
 * @returns {import("fs").FSWatcher | null}
 */
function watchDirectory(dir, onEvent) {
  try {
    return watch(dir, (_eventType, filename) =>
      onEvent(filename == null ? null : filename.toString()),
    );
  } catch (error) {
    if (isMissingDirectoryError(error)) return null;
    throw error;
  }
}

/**
 * @param {unknown} error
 * @returns {boolean}
 */
function isMissingDirectoryError(error) {
  const code = /** @type {NodeJS.ErrnoException} */ (error)?.code;
  return code === "ENOENT" || code === "ENOTDIR";
}

/**
 * @param {string} root
 * @param {string} path
 * @returns {string}
 */
function relativeFromRoot(root, path) {
  return path.startsWith(`${root}/`) ? path.slice(root.length + 1) : path;
}
