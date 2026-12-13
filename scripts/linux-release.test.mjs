import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, writeFileSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { generateKeyPairSync, randomBytes, verify, createHash } from "node:crypto";
import { signMinisign, verifyManifest } from "./release-signing.mjs";

test("Linux manifests distinguish Debian and AppImage and bind the desktop version", t => {
  const dir = mkdtempSync(join(tmpdir(),"ca-update-"));
  t.after(()=>rmSync(dir,{recursive:true,force:true}));
  const {privateKey, publicKey} = generateKeyPairSync("ed25519");
  const keyId = randomBytes(8);
  const secret = Buffer.alloc(158);
  secret.write("Ed");
  keyId.copy(secret,54);
  privateKey.export({format:"der",type:"pkcs8"}).subarray(-32).copy(secret,62);
  publicKey.export({format:"der",type:"spki"}).subarray(-32).copy(secret,94);
  const key = "untrusted comment: test\n"+secret.toString("base64");
  const {version} = JSON.parse(readFileSync("apps/gui/package.json"));
  const generate = (...args)=>JSON.parse(execFileSync(process.execPath,
    ["apps/gui/scripts/tauri-update-manifest.mjs","https://example.org/",...args],{stdio:"pipe"}));
  const inputs = [];
  for (const arch of ["x86_64","aarch64"]) for (const ext of ["deb","AppImage"]) {
    const name = arch+"."+ext;
    const file = join(dir,name);
    const bytes = Buffer.from(name);
    const sig = signMinisign(bytes,name,key,undefined,version);
    assert.throws(()=>verifyManifest(bytes,sig));
    assert.ok(verify(null,createHash("blake2b512").update(bytes).digest(),publicKey,
      Buffer.from(sig.split("\n")[1],"base64").subarray(10)));
    writeFileSync(file,bytes);
    writeFileSync(file+".sig",Buffer.from(sig).toString("base64"));
    inputs.push("linux-"+arch+"-"+ext.toLowerCase()+"="+file);
  }
  const result=generate(...inputs);
  assert.equal(Object.keys(result.platforms).length,4);
  assert.equal(result.platforms["linux-aarch64-deb"].url,"https://example.org/aarch64.deb");
  assert.throws(()=>generate(inputs[0].replace("-deb=","-appimage=")));
});
