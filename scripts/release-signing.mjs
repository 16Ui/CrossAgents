import { createHash, createPrivateKey, createPublicKey, scryptSync, sign, verify } from "node:crypto";

export const TAURI_UPDATE_PUBKEY =
  "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEVEMDE3NTNCN0RGODYzRjgKUldUNFkvaDlPM1VCN1FJOGlSaVczK2dHNzluVEdoYzFsZ2QwcTI3UUE5cjloL2dndW0wL1JnS08K";

function die(message) { throw new Error(message); }

export function verifyManifest(bytes, signature) {
  const pub = Buffer.from(TAURI_UPDATE_PUBKEY,"base64").toString().trim().split(/\r?\n/)[1];
  const raw = Buffer.from(pub,"base64");
  const key = createPublicKey({
    key: Buffer.concat([Buffer.from("302a300506032b6570032100","hex"),raw.subarray(10)]),
    format:"der", type:"spki",
  });
  const [,line,comment,global] = signature.trim().split(/\r?\n/);
  const packet = Buffer.from(line,"base64");
  const sig = packet.subarray(10);
  if (packet.subarray(0,2).toString() !== "ED" || !packet.subarray(2,10).equals(raw.subarray(2,10))
      || !verify(null,createHash("blake2b512").update(bytes).digest(),key,sig)
      || !comment.startsWith("trusted comment: ")
      || !verify(null,Buffer.concat([sig,Buffer.from(comment.slice(17))]),key,Buffer.from(global,"base64"))) {
    throw new Error("Invalid release signature");
  }
}

/** Decrypts a standard Minisign / rsign2 secret key (base64-wrapped or 2-line text). */
function loadMinisignSecretKey(rawKey, expectedPubkeyB64) {
  const raw = rawKey.trim();
  const text = raw.includes("\n") ? raw : Buffer.from(raw, "base64").toString("utf8").trim();
  const lines = text.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
  if (lines.length < 2) die("Minisign 私钥格式无效");
  const blob = Buffer.from(lines[1], "base64");
  if (blob.length !== 158) die(`Minisign 私钥长度异常：${blob.length}`);
  const sigAlg = blob.subarray(0, 2).toString("ascii");
  const kdfAlg = blob.subarray(2, 4).toString("ascii");
  if (sigAlg !== "Ed") die(`不支持的 Minisign 签名算法：${sigAlg}`);

  let payload;
  if (kdfAlg === "Sc") {
    const salt = blob.subarray(6, 38);
    const ops = Number(blob.readBigUInt64LE(38));
    const mem = Number(blob.readBigUInt64LE(46));
    const r = 8;
    let N;
    let p;
    if (ops < mem / 32) {
      p = 1;
      const maxN = Math.floor(ops / (r * 4));
      N = 1;
      while (N * 2 <= maxN) N *= 2;
    } else {
      const maxN = Math.floor(mem / (r * 128));
      N = 1;
      while (N * 2 <= maxN) N *= 2;
      p = Math.max(1, Math.floor(ops / (4 * r * N)));
    }
    const password = process.env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ?? "";
    const stream = scryptSync(password, salt, 104, { N, r, p, maxmem: mem * 2 });
    payload = Buffer.alloc(104);
    for (let i = 0; i < 104; i++) payload[i] = blob[54 + i] ^ stream[i];
  } else if (kdfAlg === "\0\0") {
    payload = blob.subarray(54, 158);
  } else {
    die(`不支持的 Minisign KDF 算法：${kdfAlg}`);
  }

  const keyId = payload.subarray(0, 8);
  const seed = payload.subarray(8, 40);
  const pk = payload.subarray(40, 72);
  const pkcs8Prefix = Buffer.from("302e020100300506032b657004220420", "hex");
  const privateKey = createPrivateKey({
    key: Buffer.concat([pkcs8Prefix, seed]),
    format: "der",
    type: "pkcs8",
  });
  const derivedPk = createPublicKey(privateKey).export({ format: "der", type: "spki" }).subarray(-32);
  if (!derivedPk.equals(pk)) {
    die("Minisign 私钥解密失败（密码错误或密钥损坏）");
  }
  if (expectedPubkeyB64) {
    const pubText = expectedPubkeyB64.includes("\n")
      ? expectedPubkeyB64
      : Buffer.from(expectedPubkeyB64, "base64").toString("utf8").trim();
    const pubLine = pubText.split(/\r?\n/).map((l) => l.trim()).filter((l) => l && !l.startsWith("untrusted comment:"))[0];
    if (pubLine) {
      const pubBlob = Buffer.from(pubLine, "base64");
      if (pubBlob.length === 42 && !pubBlob.subarray(10, 42).equals(derivedPk)) {
        die("Minisign 私钥与发布公钥（TAURI_UPDATE_PUBKEY）不匹配");
      }
    }
  }
  return { keyId, privateKey };
}

/** Signs bytes in standard Minisign prehashed mode ("ED" + BLAKE2b-512 + trusted comment). */
export function signMinisign(bytes, fileName, rawKey, expectedPubkeyB64, version) {
  const { keyId, privateKey } = loadMinisignSecretKey(rawKey, expectedPubkeyB64);
  const digest = createHash("blake2b512").update(bytes).digest();
  const sig = sign(null, digest, privateKey);
  const sigBlob = Buffer.concat([Buffer.from("ED", "ascii"), keyId, sig]);
  const ts = Math.floor(Date.now() / 1000);
  const trustedComment = `timestamp:${ts}\tfile:${fileName}\t` + (version ? `version:${version}` : "hashed");
  const globalSig = sign(null, Buffer.concat([sig, Buffer.from(trustedComment, "utf8")]), privateKey);
  const keyHex = Buffer.from(keyId).reverse().toString("hex").toUpperCase();
  return [
    `untrusted comment: signature from CrossAgents release key ${keyHex}`,
    sigBlob.toString("base64"),
    `trusted comment: ${trustedComment}`,
    globalSig.toString("base64"),
    "",
  ].join("\n");
}
