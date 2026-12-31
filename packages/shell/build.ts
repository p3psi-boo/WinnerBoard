import { $ } from "bun";
import { cp, lstat, mkdir, mkdtemp, realpath, rename, rm, writeFile } from "node:fs/promises";
import { basename, dirname, join, resolve } from "node:path";
import images from "./src/images.json";

const [source, destination, extra] = Bun.argv.slice(2);
if (!source || !destination?.endsWith(".pkb") || extra !== undefined ||
    !(await lstat(join(source, "main.tsx"))).isFile()) {
  throw new TypeError("Usage: bun run build:custom SOURCE_DIRECTORY OUTPUT.pkb (entry: main.tsx)");
}
const root = resolve(source);
await mkdir(dirname(destination), { recursive: true });
const output = join(await realpath(dirname(destination)), basename(destination));
if (output === join(import.meta.dir, "dist/shell.pkb")) {
  throw new Error("Keep the default Shell available for recovery");
}

// PocketJS resolves images relative to the entry. Stage beside our workspace
// dependencies so a standalone source tree needs neither copies nor an install.
const project = await mkdtemp(join(import.meta.dir, ".pocket/custom-"));
try {
  const src = join(project, "src");
  await cp(root, src, {
    recursive: true,
    filter: async path => {
      const name = basename(path);
      if (path !== root && (name.startsWith(".") || name === "node_modules" || name === "dist" || path === output)) return false;
      const info = await lstat(path);
      return info.isDirectory() || info.isFile();
    },
  });
  for (const asset of [...Object.keys(images), "images.json"]) {
    await cp(join(import.meta.dir, "src", asset), join(src, asset), { force: false });
  }
  const config = join(project, "pocket.host.config.ts");
  await writeFile(config, 'export { default } from "../../pocket.host.config";\n');
  const staging = await mkdtemp(join(dirname(output), ".publish-"));
  try {
    const bundle = join(staging, "shell.pkb");
    await $`pocket compile --config ${config} --output ${bundle}`.env({ ...process.env, WINNERBOARD_PREVIEW: undefined });
    await rename(bundle, output);
    console.log("Published:", output);
  } finally {
    await rm(staging, { recursive: true, force: true });
  }
} finally {
  await rm(project, { recursive: true, force: true });
}
