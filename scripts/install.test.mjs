import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { access, chmod, mkdir, mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const installer = fileURLToPath(new URL("./install.sh", import.meta.url));
const assetOs = { darwin: "macos", linux: "linux" }[process.platform];
const assetArch = { arm64: "arm64", x64: "x64" }[process.arch];

async function publishRelease(version, { checksum } = {}) {
  const root = await mkdtemp(join(tmpdir(), "bobby-install-"));
  const base = join(root, "downloads");
  const stage = `bobby-browser-${version}-${assetOs}-${assetArch}`;
  const build = join(root, "build", stage);
  await mkdir(build, { recursive: true });
  await writeFile(join(build, "bobby"), `#!/bin/sh\necho bobby ${version}\n`);
  await chmod(join(build, "bobby"), 0o755);
  const release = join(base, `v${version}`);
  await mkdir(release, { recursive: true });
  const asset = `${stage}.tar.gz`;
  const tar = spawnSync("tar", ["-czf", join(release, asset), "-C", join(root, "build"), stage]);
  assert.equal(tar.status, 0, String(tar.stderr));
  const digest = createHash("sha256").update(await readFile(join(release, asset))).digest("hex");
  await writeFile(join(release, `${asset}.sha256`), `${checksum ?? digest}  ${asset}\n`);
  await writeFile(join(base, "LATEST"), `${version}\n`);
  return { root, base: pathToFileURL(base).href };
}

function runInstaller(root, base) {
  return spawnSync("bash", [installer], {
    env: {
      PATH: process.env.PATH,
      HOME: root,
      INSTALL_DIR: join(root, "bin"),
      BOBBY_SHARE_DIR: join(root, "share"),
      BOBBY_DOWNLOAD_BASE: base,
    },
    encoding: "utf8",
  });
}

test("install.sh installs the LATEST release from the download base", async () => {
  const { root, base } = await publishRelease("9.9.9");
  const result = runInstaller(root, base);
  assert.equal(result.status, 0, result.stderr);
  const installed = spawnSync(join(root, "bin", "bobby"), { encoding: "utf8" });
  assert.equal(installed.stdout.trim(), "bobby 9.9.9");
});

test("install.sh refuses an archive whose SHA-256 does not match", async () => {
  const { root, base } = await publishRelease("9.9.8", { checksum: "0".repeat(64) });
  const result = runInstaller(root, base);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /SHA-256 mismatch/);
  await assert.rejects(access(join(root, "bin", "bobby")));
});
