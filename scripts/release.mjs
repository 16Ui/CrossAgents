// 发一个版本：改版本号 → 提交 → 打 tag → 打包并发到 CrossAgents-releases → 推 main 和 tag。
//
// 两条版本线：桌面（apps/gui 和它捆的 CLI，一个版本号）和 Hub（crates/hub，自己计数）。
//
// 用法：
//   node scripts/release.mjs              # 两条线一起发：各自补丁位 +1
//   node scripts/release.mjs 0.2.0        # 指定桌面版本（--hub-only 时是 Hub 版本）
//   node scripts/release.mjs --dry-run    # 只跑检查，什么都不改
//   node scripts/release.mjs --skip-publish  # 只提交和打 tag，不打包、不推（排查用）
//   node scripts/release.mjs --hub-only   # 只发 Hub：只动 crates/hub 版本，tag 是 hub-v<版本>
//   node scripts/release.mjs --gui-only   # 只发桌面：tag 是 gui-v<版本>；Hub 的 crate 有改动就不让发
//
// 默认模式下，Hub 的 crate 自上一个 Hub 版本起有改动才发新的 Hub 版本，否则沿用上一份
// hub-latest.json：桌面随包的 Hub 二进制和 Hub 通道因此始终是同一个版本。
//
// 顺序是故意这样排的：先在本地提交打 tag，打包发布成功之后才 push。发布失败时远端仍然干净，
// 删掉本地 tag 重来即可；反过来先 push 的话，远端会留下一个没有对应安装包的 tag。
// release 先建成草稿，资产核对齐全之后才公开：打包或上传中途失败不会让老客户端解析到半成品。

import { execFileSync, execSync } from "node:child_process";
import { createHash } from "node:crypto";
import { signMinisign, TAURI_UPDATE_PUBKEY } from "./release-signing.mjs";
import { copyFileSync, existsSync, mkdtempSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = fileURLToPath(new URL("..", import.meta.url));
const RELEASES_REPO = "L1nkkkk/CrossAgents-releases";
const TAURI_UPDATE_ENDPOINT = `https://github.com/${RELEASES_REPO}/releases/latest/download/latest.json`;
const args = process.argv.slice(2);
const dryRun = args.includes("--dry-run");
const skipPublish = args.includes("--skip-publish");
const hubOnly = args.includes("--hub-only");
const guiOnly = args.includes("--gui-only");
const wanted = args.find((a) => !a.startsWith("--"));

/** "both" 两条线一起发；"hub" / "gui" 只发一条，版本号、tag 和产物都只动那一条。 */
const line = hubOnly ? "hub" : guiOnly ? "gui" : "both";
if (hubOnly && guiOnly) die("--hub-only 和 --gui-only 不能同时用");

function run(command, options = {}) {
  return execSync(command, { cwd: ROOT, encoding: "utf8", stdio: "pipe", ...options }).trim();
}

/** `git` with an argv, so a tag name can never be read as shell syntax. */
function git(args) {
  return execFileSync("git", args, { cwd: ROOT, encoding: "utf8", stdio: "pipe" }).trim();
}

/** `git` for a command that may fail (a tag that is not there yet, say): "" then. */
function tryGit(args) {
  try {
    return git(args);
  } catch {
    return "";
  }
}

/** Shows its output as it goes: these are the long steps, and silence looks like a hang. */
function runLoud(command, options = {}) {
  execSync(command, { cwd: ROOT, stdio: "inherit", ...options });
}

function step(text) {
  console.log(`\n\x1b[36m▸ ${text}\x1b[0m`);
}

function die(message) {
  console.error(`\n\x1b[31m✗ ${message}\x1b[0m`);
  process.exit(1);
}

// `cargo build --release` has to write into the repository's own target/, because that is
// where scripts/tauri-bundle.mjs copies the hub binaries from.
const buildEnv = { ...process.env };
delete buildEnv.CARGO_TARGET_DIR;

// ---------------------------------------------------------------------------- preflight

step("检查仓库状态");

const branch = run("git rev-parse --abbrev-ref HEAD");
if (branch !== "main") die(`当前在 ${branch}，发版要在 main 上`);

if (run("git status --porcelain")) {
  die("工作区有未提交的改动；发版提交只应包含版本号，先把它们处理掉");
}

// A release built from a commit nobody else has is fine; one built from a stale main is not.
run("git fetch origin main");
const behind = run("git rev-list --count HEAD..origin/main");
if (behind !== "0") die(`落后 origin/main ${behind} 个提交，先 git pull`);

const cargoPath = new URL("../Cargo.toml", import.meta.url);
const hubCargoPath = new URL("../crates/hub/Cargo.toml", import.meta.url);
const guiPkgPath = new URL("../apps/gui/package.json", import.meta.url);
const guiLockPath = new URL("../apps/gui/package-lock.json", import.meta.url);

const cargoToml = readFileSync(cargoPath, "utf8");
const cliVersion = /\[workspace\.package\][^[]*?\nversion\s*=\s*"([^"]+)"/.exec(cargoToml)?.[1];
if (!cliVersion) die("Cargo.toml 里找不到 [workspace.package] 的 version");

const hubCargoToml = readFileSync(hubCargoPath, "utf8");
const hubVersion = /^version\s*=\s*"([^"]+)"/m.exec(hubCargoToml)?.[1];
if (!hubVersion) die("crates/hub/Cargo.toml 里找不到 version");

const guiVersion = JSON.parse(readFileSync(guiPkgPath, "utf8")).version;
if (guiVersion !== cliVersion) {
  die(`桌面（apps/gui ${guiVersion}）和它捆的 CLI（${cliVersion}）必须是一个版本号`);
}

// Hub 的 crate 自上一个 Hub 版本起有没有改动：默认模式下有改动才发新的 Hub 版本，--gui-only
// 下有改动就不让发（随包的 Hub 会和 Hub 通道对不上）。`crates/cli` 在内：Hub 二进制出自那里。
const HUB_PATHS = [
  "crates/cli", "crates/hub", "crates/drivers", "crates/plugins", "crates/core",
  "crates/orchestrator", "crates/node", "crates/api-types", "crates/store-sqlite", "crates/link",
];
const hubSince = tryGit(["describe", "--tags", "--abbrev=0", "--match", "hub-v*"]) || tryGit(["describe", "--tags", "--abbrev=0"]);
const hubChanged = !hubSince || git(["diff", "--name-only", `${hubSince}..HEAD`, "--", ...HUB_PATHS]) !== "";
const releaseHub = line === "hub" || (line === "both" && hubChanged);
if (line === "gui" && hubChanged) {
  die(
    `Hub 的 crate 自 ${hubSince} 起有改动：桌面随包的 Hub 会和 Hub 通道对不上。\n` +
      `  一起发：node scripts/release.mjs\n  或先发 Hub：node scripts/release.mjs --hub-only`,
  );
}

const guiNext = line === "hub" ? null : (wanted ?? bumpPatch(guiVersion));
const hubNext = releaseHub ? (line === "hub" ? (wanted ?? bumpPatch(hubVersion)) : bumpPatch(hubVersion)) : null;
for (const next of [guiNext, hubNext]) {
  if (next && !/^\d+\.\d+\.\d+$/.test(next)) die(`版本号格式不对：${next}`);
}
if (guiNext === guiVersion) die(`${guiNext} 就是当前版本`);
if (hubNext === hubVersion) die(`${hubNext} 就是当前的 Hub 版本`);

// 两条线的版本号可以撞在一起（Hub 0.4.0 和桌面 0.4.0），tag 带上线名就不会互相挡住。
const tag = line === "both" ? `v${guiNext}` : `${line}-v${line === "hub" ? hubNext : guiNext}`;
if (tryGit(["tag", "--list", tag])) die(`tag ${tag} 已存在；换个版本号，或先 git tag -d ${tag}`);
if (tryGit(["ls-remote", "--tags", "origin", tag])) die(`origin 上已经有 tag ${tag}`);

// 发到另一个仓库，要一个有 repo 权限的 token。gh 已经登录的话直接借它的。
let token = process.env.GH_TOKEN ?? process.env.GITHUB_TOKEN;
if (!token && !skipPublish) {
  try {
    token = execFileSync("gh", ["auth", "token"], { encoding: "utf8" }).trim();
  } catch {
    die("没有 GH_TOKEN，`gh auth token` 也拿不到；无法发布到 " + RELEASES_REPO + "。先 gh auth login");
  }
}
const ghEnv = { ...process.env, GH_TOKEN: token };

const released = [guiNext && `桌面 ${guiNext}`, hubNext && `Hub ${hubNext}`].filter(Boolean).join(" + ");
console.log(`  桌面 ${guiVersion} → ${guiNext ?? "（这次不发）"}`);
console.log(`  Hub  ${hubVersion} → ${hubNext ?? "（沿用上一版）"}`);
console.log(`  tag ${tag}，发到 ${RELEASES_REPO}`);
console.log(`  HEAD ${run("git rev-parse --short HEAD")} ${run("git log -1 --format=%s")}`);

// 发版前跑一遍全量 GUI 测试（含桌面路由白名单与 Tauri 打包配置校验）。只发 Hub 时桌面没动，跳过。
if (line !== "hub") {
  step("apps/gui 下 npm test（含打包与路由白名单测试）");
  try {
    runLoud("npm test", { cwd: new URL("../apps/gui", import.meta.url), env: buildEnv });
  } catch {
    die("npm test 没过；修好再发");
  }
}

if (dryRun) {
  console.log("\n--dry-run：检查都过了，没有改动任何东西。");
  process.exit(0);
}

// ---------------------------------------------------------------------------- 改版本号

step(`写入版本号（${released}）`);

// 先算好、查过再写，出错时不留下只改了一半的文件。
if (guiNext) {
  // 只替换 [workspace.package] 那一处，别碰依赖项自己的 version。
  writeFileSync(
    cargoPath,
    cargoToml.replace(
      /(\[workspace\.package\][^[]*?\nversion\s*=\s*")[^"]+(")/,
      `$1${guiNext}$2`,
    ),
  );
  const lockText = bumpedLock(readFileSync(guiLockPath, "utf8"), guiVersion, guiNext);
  bumpJson(guiPkgPath, guiVersion, guiNext, 1);
  writeFileSync(guiLockPath, lockText);
  console.log("  Cargo.toml · apps/gui/package.json · apps/gui/package-lock.json");
}
if (hubNext) {
  writeFileSync(hubCargoPath, hubCargoToml.replace(/^version\s*=\s*"[^"]+"/m, `version = "${hubNext}"`));
  console.log("  crates/hub/Cargo.toml");
}

// ---------------------------------------------------------------------------- 构建

// 桌面壳要把 CLI、Hub 和 link 三个二进制当 sidecar 带上；只发 Hub 时用不上 link。
const packages = line === "hub" ? "-p crossagents-cli" : "-p crossagents-cli -p crossagents-link";
step(`cargo build --release ${packages}（顺带刷新 Cargo.lock）`);
runLoud(`cargo build --release ${packages}`, { env: buildEnv });

const changed = run("git status --porcelain");
if (!changed.includes("Cargo.lock")) {
  console.log("  （Cargo.lock 没变化，继续）");
}

// ---------------------------------------------------------------------------- 提交打 tag

step(`提交并打 tag ${tag}`);
const staged = [
  ...(guiNext ? ["Cargo.toml", "apps/gui/package.json", "apps/gui/package-lock.json"] : []),
  ...(hubNext ? ["crates/hub/Cargo.toml"] : []),
  "Cargo.lock",
];
execFileSync("git", ["add", ...staged], { cwd: ROOT, stdio: "inherit" });
const message = `chore: 发布 ${released}\n`;
execFileSync("git", ["commit", "-F", "-"], { cwd: ROOT, input: message, stdio: ["pipe", "inherit", "inherit"] });
execFileSync("git", ["tag", tag], { cwd: ROOT, stdio: "inherit" });

if (skipPublish) {
  console.log(`\n--skip-publish：已提交并打好 ${tag}，没有打包也没有 push。`);
  if (line !== "hub") {
    console.log(`  继续： npm --prefix apps/gui run tauri:bundle  然后上传并  git push origin main ${tag}`);
  }
  console.log(`  撤销： git tag -d ${tag} && git reset --hard HEAD~1`);
  process.exit(0);
}

// ---------------------------------------------------------------------------- 打包发布

// 另一条线的清单要从上一个 release 带过来：先记下它是哪个，别等新 release 建好之后才去取。
let previousTag = "";
try {
  const view = execFileSync("gh", ["release", "view", "--repo", RELEASES_REPO, "--json", "tagName"], {
    encoding: "utf8",
    env: ghEnv,
  });
  previousTag = JSON.parse(view).tagName ?? "";
} catch {
  console.warn("  读不到上一个 release；另一条线的清单可能带不过来");
}

// 先建草稿 release 再上传产物：中途失败时老客户端解析 releases/latest/download/... 不会 404，
// 也不会在远端留下一个空 release。
step(`在 ${RELEASES_REPO} 建草稿 ${tag}`);
try {
  execFileSync("gh", ["release", "view", tag, "--repo", RELEASES_REPO], { stdio: "pipe", env: ghEnv });
  console.log("  已存在，直接用");
} catch {
  execFileSync(
    "gh",
    [
      "release",
      "create",
      tag,
      "--repo",
      RELEASES_REPO,
      "--title",
      released,
      "--notes",
      `CrossAgents ${released}`,
      "--draft",
    ],
    { stdio: "inherit", env: ghEnv },
  );
}

step(line === "hub" ? "读取签名密钥" : "打包 Tauri 并生成更新清单（几分钟）");
const signingKeyPath = join(homedir(), ".tauri", "crossagents.key");
const signingKey = process.env.TAURI_SIGNING_PRIVATE_KEY ?? (existsSync(signingKeyPath) ? readFileSync(signingKeyPath, "utf8").trim() : "");
if (!signingKey) {
  die(`找不到 Tauri 签名私钥（TAURI_SIGNING_PRIVATE_KEY 或 ${signingKeyPath}）`);
}
const tauriEnv = {
  ...buildEnv,
  CROSSAGENTS_TAURI_UPDATE_ENDPOINT: TAURI_UPDATE_ENDPOINT,
  CROSSAGENTS_TAURI_UPDATE_PUBKEY: process.env.CROSSAGENTS_TAURI_UPDATE_PUBKEY ?? TAURI_UPDATE_PUBKEY,
  TAURI_SIGNING_PRIVATE_KEY: signingKey,
};
const nsisDir = fileURLToPath(new URL("../apps/gui/src-tauri/target/release/bundle/nsis", import.meta.url));

/** 本次要上传的文件，以及上传后必须能在 release 上看到的资产名。 */
const uploads = [];
const want = [];

if (guiNext) {
  try {
    runLoud("npm run tauri:bundle", {
      cwd: new URL("../apps/gui", import.meta.url),
      env: tauriEnv,
    });
  } catch {
    die(
      `打包失败。草稿 ${tag} 还留在 ${RELEASES_REPO}（对外不可见），本地回到发版前：\n` +
        `  git tag -d ${tag} && git reset --hard HEAD~1\n` +
        `  gh release delete ${tag} --repo ${RELEASES_REPO} --yes\n` +
        `修好之后重跑 node scripts/release.mjs ${guiNext}`,
    );
  }

  const nsisExe = readdirSync(nsisDir).find((f) => f.endsWith(`_${guiNext}_x64-setup.exe`));
  if (!nsisExe || !existsSync(join(nsisDir, `${nsisExe}.sig`))) {
    die(`在 ${nsisDir} 找不到签名后的 NSIS 安装包或 .sig 文件`);
  }
  const assetName = `CrossAgents-Tauri-${guiNext}-x64-setup.exe`;
  const assetPath = join(nsisDir, assetName);
  const sigPath = `${assetPath}.sig`;
  if (nsisExe !== assetName) {
    copyFileSync(join(nsisDir, nsisExe), assetPath);
    copyFileSync(join(nsisDir, `${nsisExe}.sig`), sigPath);
  }
  const manifestPath = join(nsisDir, "latest.json");
  const manifest = execFileSync(
    process.execPath,
    [
      "scripts/tauri-update-manifest.mjs",
      `https://github.com/${RELEASES_REPO}/releases/download/${tag}/`,
      `windows-x86_64=${assetPath}`,
    ],
    { cwd: fileURLToPath(new URL("../apps/gui", import.meta.url)), encoding: "utf8" },
  );
  writeFileSync(manifestPath, manifest);
  uploads.push(assetPath, sigPath, manifestPath);
  want.push(assetName, `${assetName}.sig`, "latest.json");
}

// 独立 Hub 二进制与签名升级清单（供移动端和桌面端远程升级 Hub）
if (hubNext) {
  step("打包独立 Hub 二进制并签名 hub-latest.json");
  const builtHubExe = fileURLToPath(new URL("../target/release/crossagents-hub.exe", import.meta.url));
  if (!existsSync(builtHubExe)) {
    die(`找不到已构建的 Hub 二进制：${builtHubExe}`);
  }
  // 只发 Hub 时没有 NSIS 目录可放，产物放临时目录。
  const hubDir = line === "hub" ? mkdtempSync(join(tmpdir(), "crossagents-hub-")) : nsisDir;
  const hubAssetName = `crossagents-hub-${hubNext}-windows-x86_64.exe`;
  const hubAssetPath = join(hubDir, hubAssetName);
  copyFileSync(builtHubExe, hubAssetPath);
  const hubSha256 = sha256File(hubAssetPath);
  const hubSize = statSync(hubAssetPath).size;
  const hubManifest = {
    schema: 1,
    version: hubNext,
    pub_date: new Date().toISOString(),
    notes: `CrossAgents hub ${hubNext}`,
    platforms: {
      "windows-x86_64": {
        url: `https://github.com/${RELEASES_REPO}/releases/download/${tag}/${hubAssetName}`,
        sha256: hubSha256,
        size: hubSize,
      },
    },
  };
  const hubManifestJson = JSON.stringify(hubManifest, null, 2) + "\n";
  const hubManifestPath = join(hubDir, "hub-latest.json");
  const hubManifestSigPath = join(hubDir, "hub-latest.json.sig");
  writeFileSync(hubManifestPath, hubManifestJson, "utf8");
  const hubManifestSig = signMinisign(
    Buffer.from(hubManifestJson, "utf8"),
    "hub-latest.json",
    signingKey,
    tauriEnv.CROSSAGENTS_TAURI_UPDATE_PUBKEY,
  );
  writeFileSync(hubManifestSigPath, hubManifestSig, "utf8");
  console.log(`  · ${hubAssetName} (${(hubSize / 1048576).toFixed(1)} MB, sha256=${hubSha256.slice(0, 12)}…)`);
  console.log("  · hub-latest.json + hub-latest.json.sig");
  uploads.push(hubAssetPath, hubManifestPath, hubManifestSigPath);
  want.push(hubAssetName, "hub-latest.json", "hub-latest.json.sig");
}

// 这次没发的那条线，把它的清单原样带到新 release 上：老客户端按 releases/latest 解析，
// 新 release 一旦成了 latest，缺了它那条线就 404。清单里的资产地址指向各自的 release，
// 原样搬过来仍然有效。
const carried = [
  ...(guiNext ? [] : ["latest.json"]),
  ...(hubNext ? [] : ["hub-latest.json", "hub-latest.json.sig"]),
];
if (carried.length) {
  const carryDir = mkdtempSync(join(tmpdir(), "crossagents-carry-"));
  for (const name of carried) {
    try {
      execFileSync(
        "gh",
        [
          "release",
          "download",
          ...(previousTag ? [previousTag] : []),
          "--repo",
          RELEASES_REPO,
          "--pattern",
          name,
          "--dir",
          carryDir,
          "--clobber",
        ],
        { stdio: "pipe", env: ghEnv },
      );
    } catch {
      console.warn(`  上一个 release 里没有 ${name}，带不过来；解析 releases/latest 的老客户端会找不到它`);
      continue;
    }
    uploads.push(join(carryDir, name));
    want.push(name);
  }
}

step("上传到 " + RELEASES_REPO);
try {
  execFileSync(
    "gh",
    ["release", "upload", tag, ...uploads, "--repo", RELEASES_REPO, "--clobber"],
    { stdio: "inherit", env: ghEnv },
  );
} catch {
  die(
    `上传失败。草稿 ${tag} 还留在 ${RELEASES_REPO}（对外不可见），远端还没推 main/tag，本地回到发版前：\n` +
      `  git tag -d ${tag} && git reset --hard HEAD~1\n` +
      `  gh release delete ${tag} --repo ${RELEASES_REPO} --yes`,
  );
}

// ---------------------------------------------------------------------------- 核对与 push

// 核对在 push 之前：发不全的时候，源仓库还没留下一个指向半成品的 tag。
step("核对 " + RELEASES_REPO);
const view = execFileSync(
  "gh",
  ["release", "view", tag, "--repo", RELEASES_REPO, "--json", "name,isDraft,assets"],
  { encoding: "utf8", env: ghEnv },
);
const release = JSON.parse(view);
for (const a of release.assets) console.log(`  · ${a.name} (${(a.size / 1048576).toFixed(1)} MB)`);

const missing = want.filter((w) => !release.assets.some((a) => a.name === w));
if (missing.length) {
  die(`release 缺少：${missing.join("、")}（草稿还留在 ${RELEASES_REPO}，不要公开它）`);
}

// 资产齐了才公开：公开之后老客户端就能解析到 releases/latest/download/...。
step("公开 " + tag);
execFileSync("gh", ["release", "edit", tag, "--repo", RELEASES_REPO, "--draft=false"], {
  stdio: "inherit",
  env: ghEnv,
});
const published = JSON.parse(
  execFileSync("gh", ["release", "view", tag, "--repo", RELEASES_REPO, "--json", "isDraft"], {
    encoding: "utf8",
    env: ghEnv,
  }),
);
if (published.isDraft) {
  die(`还是草稿，没人能下载：gh release edit ${tag} --repo ${RELEASES_REPO} --draft=false`);
}

step("推 main 和 tag");
execFileSync("git", ["push", "origin", "main", tag], { cwd: ROOT, stdio: "inherit" });

console.log(`\n\x1b[32m✓ ${released} 发完了\x1b[0m`);
console.log(`  https://github.com/${RELEASES_REPO}/releases/tag/${tag}`);

function bumpPatch(v) {
  const [major, minor, patch] = v.split(".").map(Number);
  return `${major}.${minor}.${patch + 1}`;
}

/** 把 JSON 文件里的版本号换掉，并确认换到的处数和预期一致——少了多了都说明文件结构变了。 */
/**
 * package-lock 里属于本项目的版本号只有根对象和 packages[""] 两处，都在文件开头；依赖可能恰好
 * 同版本（0.2.0 的 chromium-pickle-js），不能动。改完确认除这两处外内容没变。
 */
function bumpedLock(text, from, to) {
  const before = JSON.parse(text);
  if (before.version !== from || before.packages?.[""]?.version !== from) {
    die(`package-lock.json 的版本号不是 ${from}：根对象 ${before.version}，packages[""] ${before.packages?.[""]?.version}`);
  }
  let left = 2;
  const next = text.replaceAll(`"version": "${from}"`, (hit) => (left-- > 0 ? `"version": "${to}"` : hit));
  const after = JSON.parse(next);
  const same = after.version === to && after.packages[""].version === to;
  after.version = from;
  after.packages[""].version = from;
  if (!same || JSON.stringify(after) !== JSON.stringify(before)) {
    die("package-lock.json 改版本号时碰到了别的内容；脚本不敢继续");
  }
  return next;
}

function bumpJson(path, from, to, expected) {
  const text = readFileSync(path, "utf8");
  const needle = `"version": "${from}"`;
  const hits = text.split(needle).length - 1;
  if (hits !== expected) {
    die(`${fileURLToPath(path)} 里 "version": "${from}" 出现了 ${hits} 次，预期 ${expected} 次；脚本不敢乱改`);
  }
  writeFileSync(path, text.split(needle).join(`"version": "${to}"`));
}

function sha256File(filePath) {
  return createHash("sha256").update(readFileSync(filePath)).digest("hex");
}
