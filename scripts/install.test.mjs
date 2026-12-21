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
  const releases = join(root, "releases");
  const stage = `bobby-browser-${version}-${assetOs}-${assetArch}`;
  const build = join(root, "build", stage);
  await mkdir(build, { recursive: true });
  await writeFile(join(build, "bobby"), `#!/bin/sh\necho bobby ${version}\n`);
  await chmod(join(build, "bobby"), 0o755);
  await mkdir(join(releases, "tags"), { recursive: true });
  const name = `${stage}.tar.gz`;
  const archive = join(root, name);
  const tar = spawnSync("tar", ["-czf", archive, "-C", join(root, "build"), stage]);
  assert.equal(tar.status, 0, String(tar.stderr));
  const digest = createHash("sha256").update(await readFile(archive)).digest("hex");
  const release = JSON.stringify({
    tag_name: `v${version}`,
    assets: [
      {
        name,
        browser_download_url: pathToFileURL(archive).href,
        digest: `sha256:${checksum ?? digest}`,
      },
    ],
  });
  await writeFile(join(releases, "latest"), release);
  await writeFile(join(releases, "tags", `v${version}`), release);
  return { root, releases: pathToFileURL(releases).href };
}

function runInstaller(root, releases, env = {}) {
  return spawnSync("bash", [installer], {
    env: {
      PATH: process.env.PATH,
      HOME: root,
      INSTALL_DIR: join(root, "bin"),
      BOBBY_SHARE_DIR: join(root, "share"),
      BOBBY_RELEASES_URL: releases,
      ...env,
    },
    encoding: "utf8",
  });
}

test("install.sh installs the latest release", async () => {
  const { root, releases } = await publishRelease("9.9.9");
  const result = runInstaller(root, releases);
  assert.equal(result.status, 0, result.stderr);
  const installed = spawnSync(join(root, "bin", "bobby"), { encoding: "utf8" });
  assert.equal(installed.stdout.trim(), "bobby 9.9.9");
});

test("install.sh refuses an archive whose SHA-256 does not match", async () => {
  const { root, releases } = await publishRelease("9.9.8", { checksum: "0".repeat(64) });
  const result = runInstaller(root, releases, { BOBBY_VERSION: "9.9.8" });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /SHA-256 mismatch/);
  await assert.rejects(access(join(root, "bin", "bobby")));
});
