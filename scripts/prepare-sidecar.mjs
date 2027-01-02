import { Buffer } from "node:buffer";
import { createHash } from "node:crypto";
import { access, chmod, copyFile, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import process from "node:process";
import { URL } from "node:url";

const targets = {
  "x86_64-unknown-linux-gnu": { os: "linux", arch: "amd64", extension: "" },
  "aarch64-unknown-linux-gnu": { os: "linux", arch: "arm64", extension: "" },
  "x86_64-apple-darwin": { os: "darwin", arch: "amd64", extension: "" },
  "aarch64-apple-darwin": { os: "darwin", arch: "arm64", extension: "" },
  "x86_64-pc-windows-msvc": { os: "windows", arch: "amd64", extension: ".exe" },
  "aarch64-pc-windows-msvc": { os: "windows", arch: "arm64", extension: ".exe" },
};

const hostTargets = {
  "linux:x64": "x86_64-unknown-linux-gnu",
  "linux:arm64": "aarch64-unknown-linux-gnu",
  "darwin:x64": "x86_64-apple-darwin",
  "darwin:arm64": "aarch64-apple-darwin",
  "win32:x64": "x86_64-pc-windows-msvc",
  "win32:arm64": "aarch64-pc-windows-msvc",
};

const wintun = {
  url: "https://www.wintun.net/builds/wintun-0.14.1.zip",
  checksum: "07c256185d6ee3652e09fa55c0b673e2624b565e02c4b9091c79ca7d2f24ef51",
};

function getFlag(name) {
  const index = process.argv.indexOf(name);
  return index === -1 ? undefined : process.argv[index + 1];
}

function run(command, args, env) {
  const ret = spawnSync(command, args, {
    stdio: "inherit",
    env: { ...process.env, ...env },
  });
  if (ret.status !== 0) {
    throw ret.error ?? new Error(`${command} failed with the status ${ret.status}`);
  }
}

function getBash() {
  if (process.platform !== "win32") {
    return "bash";
  }

  const ret = spawnSync("git", ["--exec-path"], { encoding: "utf8" });
  if (ret.status !== 0) {
    throw ret.error ?? new Error("Could not find Git for Windows");
  }
  return resolve(ret.stdout.trim(), "../../../bin/bash.exe");
}

async function prepareWintun(arch, outputDir) {
  const temporaryDir = await mkdtemp(join(tmpdir(), "octelium-wintun-"));

  try {
    const response = await globalThis.fetch(wintun.url, { redirect: "follow" });
    if (!response.ok) {
      throw new Error(`Could not download ${wintun.url}: ${response.status}`);
    }

    const archive = Buffer.from(await response.arrayBuffer());
    if (createHash("sha256").update(archive).digest("hex") !== wintun.checksum) {
      throw new Error("SHA-256 verification failed for Wintun");
    }

    const archivePath = join(temporaryDir, "wintun.zip");
    await writeFile(archivePath, archive);
    run(join(process.env.SystemRoot ?? "C:\\Windows", "System32", "tar.exe"), [
      "-xf", archivePath, "-C", temporaryDir,
    ]);
    await copyFile(join(temporaryDir, "wintun/bin", arch, "wintun.dll"), join(outputDir, "wintun.dll"));
  } finally {
    await rm(temporaryDir, { recursive: true, force: true });
  }
}

const target = getFlag("--target") ?? hostTargets[`${process.platform}:${process.arch}`];
const platform = targets[target];

if (!platform) {
  throw new Error(`Unsupported target: ${target ?? `${process.platform}:${process.arch}`}`);
}

const engine = getFlag("--engine") ?? (platform.os === "linux" ? "daemon" : "liboctelium");
if (!["liboctelium", "daemon"].includes(engine)) {
  throw new Error(`Unsupported engine: ${engine}`);
}
if (engine === "liboctelium" && platform.os === "windows" && process.platform !== "win32") {
  throw new Error("liboctelium can only be built for Windows on Windows");
}

const library = getFlag("--library");
const outputDir = resolve("src-tauri/binaries");
const sidecarPath = join(outputDir, `octelium-desktop-daemon-${target}${platform.extension}`);
const versionPath = join(outputDir, `octelium-desktop-daemon-${target}.version`);
const librariesPath = join(outputDir, "windows-libraries.version");

if (engine === "liboctelium") {
  const { version } = JSON.parse(await readFile(new URL("../package.json", import.meta.url), "utf8"));

  await mkdir(outputDir, { recursive: true });
  if (platform.os === "windows") {
    await rm(librariesPath, { force: true });
    await prepareWintun(platform.arch, outputDir);
  }
  if (library) {
    await copyFile(library, join(outputDir, basename(library)));
  } else {
    run(getBash(), ["scripts/build-liboctelium.sh", target]);
  }
  run("cargo", [
    "build", "--release", "--locked",
    "--manifest-path", "src-tauri/Cargo.toml",
    "--package", "octelium-daemon",
    "--target", target,
    ...(platform.os === "windows"
      ? ["--config", `target.${target}.rustflags=['-C', 'target-feature=+crt-static']`]
      : []),
  ], { OCTELIUM_DESKTOP_VERSION: version });

  await copyFile(
    join("src-tauri/target", target, `release/octelium-desktop-daemon${platform.extension}`),
    sidecarPath,
  );
  await chmod(sidecarPath, 0o755);
  await writeFile(versionPath, `liboctelium-${version}\n`);
  if (platform.os === "windows") {
    await writeFile(librariesPath, `${target} liboctelium-${version}\n`);
  }
  process.stdout.write(`Prepared the liboctelium daemon ${version} for ${target}\n`);
  process.exit(0);
}

const requestHeaders = { "User-Agent": "octelium-desktop-sidecar" };
if (process.env.GITHUB_TOKEN) {
  requestHeaders.Authorization = `Bearer ${process.env.GITHUB_TOKEN}`;
}

let tag = process.env.OCTELIUM_VERSION
  ?? (await readFile(new URL("../octelium-cli.version", import.meta.url), "utf8")).trim();

if (!tag || tag === "latest") {
  const response = await globalThis.fetch("https://api.github.com/repos/octelium/octelium/releases/latest", {
    headers: requestHeaders,
  });
  if (!response.ok) {
    throw new Error(`Could not resolve the latest Octelium release: ${response.status}`);
  }
  tag = (await response.json()).tag_name;
}

if (!/^[A-Za-z0-9._-]+$/.test(tag)) {
  throw new Error(`Invalid Octelium release tag: ${tag}`);
}

const archiveExtension = platform.os === "windows" ? "zip" : "tar.gz";
const archiveName = `octelium-${platform.os}-${platform.arch}.${archiveExtension}`;
const checksumName = "SHA256SUMS";

await mkdir(outputDir, { recursive: true });

try {
  const currentVersion = (await readFile(versionPath, "utf8")).trim();
  await access(sidecarPath);
  let hasLibraries = true;
  if (platform.os === "windows") {
    await Promise.all(["wireguard.dll", "wintun.dll"].map((name) => access(join(outputDir, name))));
    hasLibraries = (await readFile(librariesPath, "utf8")).trim() === `${target} ${tag}`;
  }
  if (currentVersion === tag && hasLibraries) {
    process.stdout.write(`Octelium ${tag} is already prepared for ${target}\n`);
    process.exit(0);
  }
} catch (error) {
  if (!error || typeof error !== "object" || error.code !== "ENOENT") {
    throw error;
  }
}

const temporaryDir = await mkdtemp(join(tmpdir(), "octelium-sidecar-"));

try {
  const archivePath = join(temporaryDir, archiveName);
  const checksumPath = join(temporaryDir, checksumName);
  const releaseBase = `https://github.com/octelium/octelium/releases/download/${tag}`;

  for (const [url, path] of [
    [`${releaseBase}/${archiveName}`, archivePath],
    [`${releaseBase}/${checksumName}`, checksumPath],
  ]) {
    const response = await globalThis.fetch(url, { headers: requestHeaders, redirect: "follow" });
    if (!response.ok) {
      throw new Error(`Could not download ${url}: ${response.status}`);
    }
    await writeFile(path, Buffer.from(await response.arrayBuffer()));
  }

  const checksumLines = (await readFile(checksumPath, "utf8")).split(/\r?\n/);
  const checksumLine = checksumLines.find((line) => line.trim().endsWith(`  ${archiveName}`));
  const expectedChecksum = checksumLine?.trim().split(/\s+/)[0]?.toLowerCase();
  const actualChecksum = createHash("sha256")
    .update(await readFile(archivePath))
    .digest("hex");

  if (!expectedChecksum || expectedChecksum !== actualChecksum) {
    throw new Error(`SHA-256 verification failed for ${archiveName}`);
  }

  const extractedDir = join(temporaryDir, "extracted");
  await mkdir(extractedDir);
  const extraction = spawnSync("tar", ["-xf", archivePath, "-C", extractedDir], {
    encoding: "utf8",
  });
  if (extraction.status !== 0) {
    throw new Error(extraction.stderr || `Could not extract ${archiveName}`);
  }

  await copyFile(join(extractedDir, `octelium${platform.extension}`), sidecarPath);
  if (platform.os !== "windows") {
    await chmod(sidecarPath, 0o755);
  }
  if (platform.os === "windows") {
    await rm(librariesPath, { force: true });
    await copyFile(join(extractedDir, "wireguard.dll"), join(outputDir, "wireguard.dll"));
    await copyFile(join(extractedDir, "wintun.dll"), join(outputDir, "wintun.dll"));
    await writeFile(librariesPath, `${target} ${tag}\n`);
  }
  await writeFile(versionPath, `${tag}\n`);
  process.stdout.write(`Prepared Octelium ${tag} for ${target}\n`);
} finally {
  await rm(temporaryDir, { recursive: true, force: true });
}
