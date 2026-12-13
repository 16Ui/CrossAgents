import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync, readdirSync } from "node:fs";
import { signMinisign, TAURI_UPDATE_PUBKEY, verifyManifest } from "./release-signing.mjs";

const repo = "L1nkkkk/CrossAgents-releases";
const version = JSON.parse(readFileSync("apps/gui/package.json")).version;
const tag = "v" + version;
if (process.env.GITHUB_REF_TYPE === "tag" && tag !== process.env.GITHUB_REF_NAME) throw Error("Tag mismatch");
const base = "https://github.com/" + repo + "/releases/download/" + tag + "/";
const gh = (...args) => execFileSync("gh", ["release", ...args, "--repo", repo], {encoding:"utf8"});
const assets = () => JSON.parse(gh("view",tag,"--json","assets")).assets;
for (const name of ["latest.json","hub-latest.json","hub-latest.json.sig"]) {
  gh("download",tag,"-p",name,"-O",name);
}
const desktop = JSON.parse(readFileSync("latest.json"));
const original = readFileSync("hub-latest.json");
verifyManifest(original, readFileSync("hub-latest.json.sig","utf8"));
const hub = JSON.parse(original);
const expected = /^version\s*=\s*"([^"]+)"/m.exec(readFileSync("crates/hub/Cargo.toml","utf8"))[1];
if (desktop.version !== version || hub.version !== expected) throw Error("Release version mismatch");
const digest = path => createHash("sha256").update(readFileSync(path)).digest("hex");
const installers = [];
for (const arch of ["x86_64","aarch64"]) {
  const platform = "linux-" + arch;
  const name = "crossagents-hub-" + expected + "-" + platform;
  const bytes = readFileSync("out/" + name);
  hub.platforms[platform] = {url:base+name, sha256:digest("out/"+name), size:bytes.length};
  const app = "out/CrossAgents-" + version + "-" + platform + ".AppImage";
  const deb = "CrossAgents-" + version + "-" + platform + ".deb";
  const debBytes = readFileSync("out/"+deb);
  const debSig = signMinisign(debBytes,deb,process.env.TAURI_SIGNING_PRIVATE_KEY,TAURI_UPDATE_PUBKEY,version);
  verifyManifest(debBytes,debSig);
  writeFileSync("out/"+deb+".sig",Buffer.from(debSig).toString("base64"));
  installers.push(platform+"-deb=out/"+deb,platform+"-appimage="+app);
  verifyManifest(readFileSync(app),Buffer.from(readFileSync(app+".sig","utf8"),"base64").toString());
}
const linux = JSON.parse(execFileSync(process.execPath,["apps/gui/scripts/tauri-update-manifest.mjs",base,...installers]));
Object.assign(desktop.platforms,linux.platforms);
const bytes = Buffer.from(JSON.stringify(hub,null,2)+"\n");
const signature = signMinisign(bytes,"hub-latest.json",process.env.TAURI_SIGNING_PRIVATE_KEY,TAURI_UPDATE_PUBKEY);
verifyManifest(bytes,signature);
writeFileSync("hub-latest.json",bytes);
writeFileSync("hub-latest.json.sig",signature);
writeFileSync("latest.json",JSON.stringify(desktop,null,2)+"\n");
const names = readdirSync("out").sort();
if (names.length !== 12) throw Error("Incomplete Linux artifacts");
writeFileSync("out/linux-SHA256SUMS",names.map(n=>digest("out/"+n)+"  "+n+"\n").join(""));
function upload(paths) {
  gh("upload",tag,...paths,"--clobber");
  const found = assets();
  for (const path of paths) {
    if (!found.some(a=>a.name===path.split("/").pop() && a.digest==="sha256:"+digest(path))) {
      throw Error("Upload verification failed: "+path);
    }
  }
}
upload(readdirSync("out").map(n=>"out/"+n));
upload(["latest.json","hub-latest.json","hub-latest.json.sig"]);
