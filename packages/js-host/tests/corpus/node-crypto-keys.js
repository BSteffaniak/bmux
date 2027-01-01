// Keys with a private and a public half, and signatures with them. What is random (signatures of
// PSS and ECDSA, the salts of encrypted keys) is only checked, not shown.
const c = require("node:crypto");
const { inspect, types } = require("util");

const T = (name, act) => {
  try { console.log(name, inspect(act(), { breakLength: Infinity, depth: 4 })); } catch (e) {
    console.log(name, "!", e.name, e.code, e.message, e.library ?? "", e.reason ?? "");
  }
};
// The examples of RFC 7520, 3.3 to 4.3, and RFC 8037, A.
const RSA = {"kty": "RSA", "n": "n4EPtAOCc9AlkeQHPzHStgAbgs7bTZLwUBZdR8_KuKPEHLd4rHVTeT-O-XV2jRojdNhxJWTDvNd7nqQ0VEiZQHz_AJmSCpMaJMRBSFKrKb2wqVwGU_NsYOYL-QtiWN2lbzcEe6XC0dApr5ydQLrHqkHHig3RBordaZ6Aj-oBHqFEHYpPe7Tpe-OfVfHd1E6cS6M1FZcD1NNLYD5lFHpPI9bTwJlsde3uhGqC0ZCuEHg8lhzwOHrtIQbS0FVbb9k3-tVTU4fg_3L_vniUFAKwuCLqKnS2BYwdq_mzSnbLY7h_qixoR7jig3__kRhuaxwUkRz5iaiQkqgc5gHdrNP5zw", "e": "AQAB", "d": "bWUC9B-EFRIo8kpGfh0ZuyGPvMNKvYWNtB_ikiH9k20eT-O1q_I78eiZkpXxXQ0UTEs2LsNRS-8uJbvQ-A1irkwMSMkK1J3XTGgdrhCku9gRldY7sNA_AKZGh-Q661_42rINLRCe8W-nZ34ui_qOfkLnK9QWDDqpaIsA-bMwWWSDFu2MUBYwkHTMEzLYGqOe04noqeq1hExBTHBOBdkMXiuFhUq1BU6l-DqEiWxqg82sXt2h-LMnT3046AOYJoRioz75tSUQfGCshWTBnP5uDjd18kKhyv07lhfSJdrPdM5Plyl21hsFf4L_mHCuoFau7gdsPfHPxxjVOcOpBrQzwQ", "p": "3Slxg_DwTXJcb6095RoXygQCAZ5RnAvZlno1yhHtnUex_fp7AZ_9nRaO7HX_-SFfGQeutao2TDjDAWU4Vupk8rw9JR0AzZ0N2fvuIAmr_WCsmGpeNqQnev1T7IyEsnh8UMt-n5CafhkikzhEsrmndH6LxOrvRJlsPp6Zv8bUq0k", "q": "uKE2dh-cTf6ERF4k4e_jy78GfPYUIaUyoSSJuBzp3Cubk3OCqs6grT8bR_cu0Dm1MZwWmtdqDyI95HrUeq3MP15vMMON8lHTeZu2lmKvwqW7anV5UzhM1iZ7z4yMkuUwFWoBvyY898EXvRD-hdqRxHlSqAZ192zB3pVFJ0s7pFc", "dp": "B8PVvXkvJrj2L-GYQ7v3y9r6Kw5g9SahXBwsWUzp19TVlgI-YV85q1NIb1rxQtD-IsXXR3-TanevuRPRt5OBOdiMGQp8pbt26gljYfKU_E9xn-RULHz0-ed9E9gXLKD4VGngpz-PfQ_q29pk5xWHoJp009Qf1HvChixRX59ehik", "dq": "CLDmDGduhylc9o7r84rEUVn7pzQ6PF83Y-iBZx5NT-TpnOZKF1pErAMVeKzFEl41DlHHqqBLSM0W1sOFbwTxYWZDm6sI6og5iTbwQGIC3gnJKbi_7k_vJgGHwHxgPaX2PnvP-zyEkDERuf-ry4c_Z11Cq9AqC2yeL6kdKT1cYF8", "qi": "3PiqvXQN0zwMeE-sBvZgi289XP9XCQF3VWqPzMKnIgQp7_Tugo6-NZBKCQsMf3HaEGBjTVJs_jcK8-TRXvaKe-7ZMaQj8VfBdYkssbu0NKDDhjJ-GtiseaDVWt7dcH0cfwxgFUHpQh7FoCrjFJ6h6ZEpMF6xmujs4qMpPz8aaI4"};
const EC = {"kty": "EC", "crv": "P-521", "x": "AHKZLLOsCOzz5cY97ewNUajB957y-C-U88c3v13nmGZx6sYl_oJXu9A5RkTKqjqvjyekWF-7ytDyRXYgCF5cj0Kt", "y": "AdymlHvOiLxXkEhayXQnNCvDX4h9htZaCJN34kfmC6pV5OhQHiraVySsUdaQkAgDPrwQrJmbnX9cwlGfP-HqHZR1", "d": "AAhRON2r9cqXX1hg-RoI6R1tX5p2rUAYdmpHZoC1XNM56KtscrX6zbKipQrCW9CGZH3T4ubpnoTKLDYJ_fF3_rJt"};
const ED = {"kty": "OKP", "crv": "Ed25519", "d": "nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A", "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"};
const TOKENS = {
  "rs256": "eyJhbGciOiJSUzI1NiIsImtpZCI6ImJpbGJvLmJhZ2dpbnNAaG9iYml0b24uZXhhbXBsZSJ9.SXTigJlzIGEgZGFuZ2Vyb3VzIGJ1c2luZXNzLCBGcm9kbywgZ29pbmcgb3V0IHlvdXIgZG9vci4gWW91IHN0ZXAgb250byB0aGUgcm9hZCwgYW5kIGlmIHlvdSBkb24ndCBrZWVwIHlvdXIgZmVldCwgdGhlcmXigJlzIG5vIGtub3dpbmcgd2hlcmUgeW91IG1pZ2h0IGJlIHN3ZXB0IG9mZiB0by4.MRjdkly7_-oTPTS3AXP41iQIGKa80A0ZmTuV5MEaHoxnW2e5CZ5NlKtainoFmKZopdHM1O2U4mwzJdQx996ivp83xuglII7PNDi84wnB-BDkoBwA78185hX-Es4JIwmDLJK3lfWRa-XtL0RnltuYv746iYTh_qHRD68BNt1uSNCrUCTJDt5aAE6x8wW1Kt9eRo4QPocSadnHXFxnt8Is9UzpERV0ePPQdLuW3IS_de3xyIrDaLGdjluPxUAhb6L2aXic1U12podGU0KLUQSE_oI-ZnmKJ3F4uOZDnd6QZWJushZ41Axf_fcIe8u9ipH84ogoree7vjbU5y18kDquDg",
  "ps384": "eyJhbGciOiJQUzM4NCIsImtpZCI6ImJpbGJvLmJhZ2dpbnNAaG9iYml0b24uZXhhbXBsZSJ9.SXTigJlzIGEgZGFuZ2Vyb3VzIGJ1c2luZXNzLCBGcm9kbywgZ29pbmcgb3V0IHlvdXIgZG9vci4gWW91IHN0ZXAgb250byB0aGUgcm9hZCwgYW5kIGlmIHlvdSBkb24ndCBrZWVwIHlvdXIgZmVldCwgdGhlcmXigJlzIG5vIGtub3dpbmcgd2hlcmUgeW91IG1pZ2h0IGJlIHN3ZXB0IG9mZiB0by4.cu22eBqkYDKgIlTpzDXGvaFfz6WGoz7fUDcfT0kkOy42miAh2qyBzk1xEsnk2IpN6-tPid6VrklHkqsGqDqHCdP6O8TTB5dDDItllVo6_1OLPpcbUrhiUSMxbbXUvdvWXzg-UD8biiReQFlfz28zGWVsdiNAUf8ZnyPEgVFn442ZdNqiVJRmBqrYRXe8P_ijQ7p8Vdz0TTrxUeT3lm8d9shnr2lfJT8ImUjvAA2Xez2Mlp8cBE5awDzT0qI0n6uiP1aCN_2_jLAeQTlqRHtfa64QQSUmFAAjVKPbByi7xho0uTOcbH510a6GYmJUAfmWjwZ6oD4ifKo8DYM-X72Eaw",
  "es512": "eyJhbGciOiJFUzUxMiIsImtpZCI6ImJpbGJvLmJhZ2dpbnNAaG9iYml0b24uZXhhbXBsZSJ9.SXTigJlzIGEgZGFuZ2Vyb3VzIGJ1c2luZXNzLCBGcm9kbywgZ29pbmcgb3V0IHlvdXIgZG9vci4gWW91IHN0ZXAgb250byB0aGUgcm9hZCwgYW5kIGlmIHlvdSBkb24ndCBrZWVwIHlvdXIgZmVldCwgdGhlcmXigJlzIG5vIGtub3dpbmcgd2hlcmUgeW91IG1pZ2h0IGJlIHN3ZXB0IG9mZiB0by4.AE_R_YZCChjn4791jSQCrdPZCNYqHXCTZH0-JZGYNlaAjP2kqaluUIIUnC9qvbu9Plon7KRTzoNEuT4Va2cmL1eJAQy3mtPBu_u_sDDyYjnAMDxXPn7XrT0lw-kvAD890jl8e2puQens_IEKBpHABlsbEPX6sFY8OcGDqoRuBomu9xQ2",
  "eddsa": "eyJhbGciOiJFZERTQSJ9.RXhhbXBsZSBvZiBFZDI1NTE5IHNpZ25pbmc.hgyY0il_MGCjP0JzlnLWG1PPOt7-09PGcvMg3AIbQR6dWbhijcNR4ki4iylGjg5BhVsPt9g7sVvpAr_MuM0KAg"
};
// One of P-256, as OpenSSL writes it: encrypted with the password "secret" in the ways of its
// versions, in a certificate, and as a compressed point.
const FILES = {
  aes256: `-----BEGIN ENCRYPTED PRIVATE KEY-----
MIH0MF8GCSqGSIb3DQEFDTBSMDEGCSqGSIb3DQEFDDAkBBC1idBOV5PK5eVCPxs4
dVbRAgIIADAMBggqhkiG9w0CCQUAMB0GCWCGSAFlAwQBKgQQFhKKaSGxA6VKVrDN
TcQ23ASBkFCsRrR9GZYXj5vC/gXD50kdZLNnsN9jnSVJlb/NRWY/o5O0VsOpZuCK
NLxMMQLeapFrudw8AMTD465h8+SqOdfCZotZOT/z9zM0td10R3xCKcWHsfhPBGkD
bUfWpQHpkOXgwMpFm0mOLVQP5ncKEiN6i2udQpEeZLGuf7xqu64lkfnynBd2kORc
bEJCSJ+zzA==
-----END ENCRYPTED PRIVATE KEY-----
`,
  des3: `-----BEGIN ENCRYPTED PRIVATE KEY-----
MIHdMEgGCSqGSIb3DQEFDTA7MCMGCSqGSIb3DQEFDDAWBBCmvvmb0DULhf3RRbzz
Fmd6AgIIADAUBggqhkiG9w0DBwQIvbKJBTkcatQEgZCypeOGJStkoX1uquYy9aKw
M/y3vUO6C715KqqyWEJ1pjko3yvbZthHa66VHcxMXBb2RzfyOo6TUMnq64BrAeqP
HpGBT7kTVMfBMY67Db0HECoUqNHkfzRor0gKtOy039zGEWGgNLqqmEfGagHdukUP
qyXyFnvV09B1bCsTXmqZZZkXNcHVutGFE/viuMJ9j/Q=
-----END ENCRYPTED PRIVATE KEY-----
`,
  scrypt: `-----BEGIN ENCRYPTED PRIVATE KEY-----
MIHsMFcGCSqGSIb3DQEFDTBKMCkGCSsGAQQB2kcECzAcBBDZAWyN8LFgFSBmZq2z
iGICAgJAAAIBCAIBATAdBglghkgBZQMEASoEELYAQmlmEZW4WvjiDYyS6kQEgZBB
qLee5keviR0Uhl1Jb5PCMJL8fUcQgD3VLK1hrxyTe9BjVlyDiQV44p/5acAq3Ceh
sGasiLtBKbloA2Io7IKDQBYCc4uGYu1ICoUAZABiPFnI5ACO9sOeOP8AZ9NJCD0R
+O570D7gNZ2rf8UbwXvpMjRDfhXRIgLtj6qoSmZg0Yd+l8z4bBXnmuIoQqbn3n8=
-----END ENCRYPTED PRIVATE KEY-----
`,
  oldAes128: `-----BEGIN EC PRIVATE KEY-----
Proc-Type: 4,ENCRYPTED
DEK-Info: AES-128-CBC,762E14C0DF31A66AF1D9182A9E63DED1

Ku9Ee7IPQ1mG5x1xppla8IkOt1iWwnYCwj9lvRV6QiSiN0IoUoGvkvwqjy/MYE2W
POpVD3goI6w72JarEdd26I/DXz5TO3QZlYdSnY973MhvaJilOJU+SSCXuN71vj5c
3mhnkTD6bi71GFKEYO1xa04pl63ATjQC+m79mm3wvi0=
-----END EC PRIVATE KEY-----
`,
  oldDes3: `-----BEGIN EC PRIVATE KEY-----
Proc-Type: 4,ENCRYPTED
DEK-Info: DES-EDE3-CBC,3323459893552BCC

OFoN/hDSbvNWqTZiFbO/SqvqyzNXS09BRyQ0ybNo452ho+xoiLn5TxRTAavZ9eAA
0zVlCPNmMvXfJNNj1hjDiZDbQfSVUAHLBScOh7Hnb7MFhwZR5XQDYLY/Be+ymZya
NBVpb+XqS+C+UhKTWd7f4mREyIqR9QKa1sqpmJ7Kx8w=
-----END EC PRIVATE KEY-----
`,
  certificate: `-----BEGIN CERTIFICATE-----
MIIBdDCCARugAwIBAgIUHU9n8Bg0vPawgdjtu5+iMUo2W6gwCgYIKoZIzj0EAwIw
DzENMAsGA1UEAwwEdGVzdDAgFw0yNzAxMDExNjI0MTVaGA8yMTI2MTIwODE2MjQx
NVowDzENMAsGA1UEAwwEdGVzdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABHwc
sQRRovHwp929qDeopAz4vKZaUctGBh3eqHj3ZvUUA9UqU2aXzSYMy7kXPbam4dMR
9flenNaHspCX10fpzaOjUzBRMB0GA1UdDgQWBBSOTDAZFJ7JebQRTIvieUArXdN9
EzAfBgNVHSMEGDAWgBSOTDAZFJ7JebQRTIvieUArXdN9EzAPBgNVHRMBAf8EBTAD
AQH/MAoGCCqGSM49BAMCA0cAMEQCIHc4qcYr1VjOvTbOMCkuCaF+qQnqEOJIGFJj
6Q0DhrHnAiBCUxyyrF0T8ZWdVpcN+NHY+9xauafScR6/G8HC/JvcEA==
-----END CERTIFICATE-----
`,
  compressed: `-----BEGIN PUBLIC KEY-----
MDkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDIgADfByxBFGi8fCn3b2oN6ikDPi8plpR
y0YGHd6oePdm9RQ=
-----END PUBLIC KEY-----
`,
  plain: `-----BEGIN EC PRIVATE KEY-----
MHcCAQEEIPfYz6tnhEh6EU5+B3dGsHpNAEMHxHX/auO7NghpM9hCoAoGCCqGSM49
AwEHoUQDQgAEfByxBFGi8fCn3b2oN6ikDPi8plpRy0YGHd6oePdm9RQD1SpTZpfN
JgzLuRc9tqbh0xH1+V6c1oeykJfXR+nNow==
-----END EC PRIVATE KEY-----
`,
};
const jwk = (key) => ({ key, format: "jwk" });
const rsa = c.createPrivateKey(jwk(RSA)), ec = c.createPrivateKey(jwk(EC)), ed = c.createPrivateKey(jwk(ED));
const p256 = c.createPrivateKey(FILES.plain);
const keys = { rsa, ec, ed, p256 };
const PSS = c.constants.RSA_PKCS1_PSS_PADDING;
const data = Buffer.from("data");

T("names", () => ["createSign", "createVerify", "sign", "verify", "createPrivateKey", "createPublicKey", "Sign", "Verify"].map((name) => [name, c[name].name, c[name].length]));
for (const [name, key] of Object.entries(keys)) {
  const open = c.createPublicKey(key);
  T(name, () => [key, open, key.type, open.type, key.asymmetricKeyType, key.asymmetricKeyDetails, open.asymmetricKeyDetails, key.symmetricKeySize, types.isKeyObject(key), Object.prototype.toString.call(key), Object.keys(key), JSON.stringify(key)]);
  for (const type of ["pkcs8", "pkcs1", "sec1", "spki", "x", undefined]) for (const format of ["pem", "der"]) {
    T(`${name} ${type} ${format}`, () => key.export({ type, format }));
    T(`${name} ${type} ${format} public`, () => open.export({ type, format }));
    T(`${name} ${type} ${format} again`, () => c.createPrivateKey({ key: key.export({ type, format }), type, format }).equals(key));
    T(`${name} ${type} ${format} again`, () => c.createPublicKey({ key: open.export({ type, format }), type, format }).equals(open));
    T(`${name} ${type} ${format} half`, () => c.createPublicKey({ key: key.export({ type, format }), type, format }).equals(open));
  }
  T(`${name} jwk`, () => [key.export({ format: "jwk" }), open.export({ format: "jwk" })]);
  T(`${name} jwk`, () => c.createPublicKey(jwk(key.export({ format: "jwk" }))).equals(open));
  T(`${name} equals`, () => Object.values(keys).flatMap((other) => [key.equals(other), open.equals(c.createPublicKey(other)), open.equals(other)]));
  // In Node what went wrong when comparing would be told by what comes next.
  try { c.createPrivateKey("x"); } catch { }
  for (const [cipher, type] of [["aes-128-cbc", "pkcs8"], ["aes-256-cbc", "pkcs8"], ["aes-192-cbc", name === "rsa" ? "pkcs1" : "sec1"]]) {
    T(`${name} ${cipher}`, () => {
      const text = key.export({ type, format: "pem", cipher, passphrase: "secret" });
      return [text.split("\n")[0], text.length, c.createPrivateKey({ key: text, passphrase: Buffer.from("secret") }).equals(key), c.createPublicKey({ key: text, passphrase: "secret" }).equals(open)];
    });
  }
}
for (const [name, key] of Object.entries(FILES)) {
  T(`file ${name}`, () => c.createPrivateKey({ key, passphrase: "secret" }).equals(p256));
  T(`file ${name} public`, () => c.createPublicKey({ key, passphrase: "secret" }).equals(c.createPublicKey(p256)));
  T(`file ${name} other`, () => c.createPrivateKey({ key, passphrase: "x" }).type);
  T(`file ${name} none`, () => c.createPrivateKey(key).type);
  T(`file ${name} none`, () => c.sign("sha256", data, key).length > 60);
  T(`file ${name} long`, () => c.createPublicKey({ key, passphrase: "a".repeat(1025) }).type);
  T(`file ${name} empty`, () => c.createPublicKey({ key, passphrase: "" }).type);
}
T("no password", () => { const key = ec.export({ type: "pkcs8", format: "der", cipher: "aes-256-cbc", passphrase: "a" }); return c.createPrivateKey({ key, type: "pkcs8", format: "der" }); });

// What is no key.
const pem = p256.export({ type: "pkcs8", format: "pem" }), der = p256.export({ type: "pkcs8", format: "der" }), sec1 = p256.export({ type: "sec1", format: "der" });
const texts = {
  empty: "", word: "x", label: pem.replace(/PRIVATE/g, "PRIVATTE"), cut: pem.slice(0, 120), "cut end": pem.replace(/-----END.*/, ""), "other end": pem.replace("END PRI", "END RSA PRI"),
  "lines of Windows": pem.replace(/\n/g, "\r\n"), around: `hello\n${pem}bye`, trimmed: pem.trim(), "a mark": `\ufeff${pem}`, "spaces after": pem.replace(/\n/g, "  \n"), "short lines": pem.replace(/\n(.{20})/g, "\n$1\n"),
  "one line": pem.replace(/\n/g, " "), indented: pem.replace(/^/gm, "  "), stars: pem.replace(/\n(\w{5})/, "\n$1*"), "other label": pem.replace(/PRIVATE/g, "EC PRIVATE"), "sec1 as pkcs8": FILES.plain.replace(/EC /g, ""),
  parameters: `-----BEGIN EC PARAMETERS-----\nBggqhkjOPQMBBw==\n-----END EC PARAMETERS-----\n${FILES.plain}`, two: FILES.plain + pem, "public too": pem + c.createPublicKey(ec).export({ type: "spki", format: "pem" }), dashes: pem.replace("KEY-----\n", "KEY-----x\n"),
  certificate: FILES.certificate, public: c.createPublicKey(ec).export({ type: "spki", format: "pem" }), bytes: Buffer.from(pem), zeros: new Uint8Array(3), hex: { key: Buffer.from(pem).toString("hex"), encoding: "hex" },
};
for (const [name, text] of Object.entries(texts)) {
  T(`text ${name}`, () => c.createPrivateKey(text).asymmetricKeyDetails);
  T(`text ${name} public`, () => c.createPublicKey(text).asymmetricKeyDetails);
}
for (const [name, key, types] of [["pkcs8", der, ["pkcs8", "pkcs1", "sec1"]], ["sec1", sec1, ["pkcs1", "sec1"]], ["more", Buffer.concat([der, data]), ["pkcs8"]], ["spki", c.createPublicKey(p256).export({ type: "spki", format: "der" }), ["spki", "pkcs1", "sec1"]]]) {
  for (const type of types) {
    T(`der ${name} as ${type}`, () => c.createPrivateKey({ key, format: "der", type }).type);
    if (name !== "spki" || type === "spki") T(`der ${name} as ${type} public`, () => c.createPublicKey({ key, format: "der", type }).type);
  }
}
const open = c.createPublicKey(rsa), secret = c.createSecretKey("a");
for (const value of [undefined, null, {}, { key: pem, format: "nope" }, { key: pem, type: "nope" }, { key: pem, format: "der" }, { key: pem, passphrase: null }, open, rsa, { key: rsa }, { key: open }, secret, { key: null, format: "jwk" }]) {
  const name = inspect(value, { depth: 1, breakLength: Infinity }).slice(0, 30).replace(/\n/g, " ");
  T(`no key ${name}`, () => c.createPrivateKey(value));
  T(`no key ${name}`, () => c.createPublicKey(value));
}
const changed = {
  nothing: {}, kind: { kty: "x" }, oct: { kty: "oct", k: "AA" }, "RSA alone": { kty: "RSA" }, "EC alone": { kty: "EC" }, "EC curve": { kty: "EC", crv: "x" }, "EC point": { kty: "EC", crv: "P-256", x: "a", y: "b" }, "EC swapped": { ...EC, x: EC.y }, "OKP alone": { kty: "OKP" }, "OKP short": { kty: "OKP", crv: "Ed25519", x: "AA" },
  "OKP curve": { ...ED, crv: "Ed1" }, "OKP number": { ...ED, d: 3 }, "OKP half": { ...ED, x: undefined }, "RSA no p": { ...RSA, p: undefined }, "RSA no dp": { ...RSA, dp: undefined }, "RSA number": { ...RSA, e: 3 }, "RSA half": { kty: "RSA", n: RSA.n, e: RSA.e }, "RSA padded": { ...RSA, e: "AQAB=" }, "more": { ...EC, use: "sig", alg: "x", key_ops: [] },
};
for (const [name, key] of Object.entries(changed)) {
  T(`jwk ${name}`, () => c.createPrivateKey(jwk(key)).asymmetricKeyType);
  T(`jwk ${name} public`, () => c.createPublicKey(jwk(key)).asymmetricKeyType);
}
for (const options of [undefined, null, "x", {}, { format: "pem" }, { type: "pkcs8" }, { format: "x", type: "pkcs8" }, { format: "jwk", type: "x" }, { format: "pem", type: "pkcs8", cipher: "aes-256-cbc" }, { format: "pem", type: "pkcs8", cipher: "nope", passphrase: "a" }, { format: "der", type: "sec1", cipher: "aes-256-cbc", passphrase: "a" }, { format: "pem", type: "pkcs8", passphrase: "a" }, { format: "pem", type: "pkcs8", cipher: 1, passphrase: "a" }, { format: "jwk", cipher: "aes-256-cbc", passphrase: "a" }]) {
  const name = inspect(options, { breakLength: Infinity });
  T(`export ${name}`, () => ec.export(options));
  T(`export ${name} public`, () => c.createPublicKey(ec).export(options));
}
T("equals", () => rsa.equals(1));
T("equals", () => [rsa.equals(secret), secret.equals(rsa)]);
T("as secret", () => c.createHmac("sha256", rsa));
T("as secret", () => c.hkdfSync("sha256", open, "", "", 3));

// The tokens of the standards, and ours made the same way.
const KINDS = { rs256: ["sha256", rsa, {}], ps384: ["sha384", rsa, { padding: PSS, saltLength: 48 }], es512: ["sha512", ec, { dsaEncoding: "ieee-p1363" }], eddsa: [null, ed, {}] };
for (const [name, [algorithm, key, options]] of Object.entries(KINDS)) {
  const [head, body, signature] = TOKENS[name].split("."), input = Buffer.from(`${head}.${body}`);
  const check = (bytes, by = input) => [key, c.createPublicKey(key)].map((half) => c.verify(algorithm, by, { key: half, ...options }, bytes));
  T(`token ${name}`, () => [check(Buffer.from(signature, "base64url")), check(Buffer.from(signature, "base64url"), data)]);
  T(`token ${name}`, () => { const ours = c.sign(algorithm, input, { key, ...options }); return [ours.length, check(ours), check(ours.subarray(1)), check(ours, data)]; });
  if (name === "rs256" || name === "eddsa") T(`token ${name}`, () => c.sign(algorithm, input, key).toString("base64url") === signature);
  if (algorithm) T(`token ${name}`, () => { const by = { key, ...options }; return [c.createVerify(algorithm).update(input).verify(by, signature, "base64url"), c.createVerify(algorithm).update(head).update(".").update(body).verify(by, c.createSign(algorithm).update(input).sign(by))]; });
}

// Each hash with each kind of key.
for (const algorithm of [null, undefined, "sha256", "RSA-SHA256", "md5", "sha1", "sha224", "sha384", "sha512", "sha512-224", "sha512-256", "sha3-224", "sha3-256", "sha3-384", "sha3-512", "nope", "blake2b512", "shake128", 1]) {
  for (const [name, key] of Object.entries(keys)) {
    T(`sign ${algorithm} ${name}`, () => { const signature = c.sign(algorithm, data, key); return [c.verify(algorithm, data, key, signature), name === "rsa" ? c.createHash("md5").update(signature).digest("hex") : ""]; });
    if (algorithm && algorithm !== "shake128") T(`Sign ${algorithm} ${name}`, () => c.createVerify(algorithm).update(data).verify(key, c.createSign(algorithm).update(data).sign(key)));
  }
}
for (const options of [{}, ...[undefined, -1, -2, -3, -4, -5, 0, 20, 32, 222, 223, "a", 1.5].map((saltLength) => ({ padding: PSS, saltLength })), { padding: 1, saltLength: 3 }, { padding: 0 }, { padding: 3 }, { padding: 4 }, { padding: 77 }, { padding: "a" }, { dsaEncoding: "x" }, { dsaEncoding: "ieee-p1363" }, { dsaEncoding: 1 }, { dsaEncoding: null }]) {
  const name = inspect(options);
  T(`options ${name}`, () => { const signature = c.sign("sha256", data, { key: rsa, ...options }); return [{}, { padding: PSS }, ...[-1, -3, -4, 32, 20, 0].map((saltLength) => ({ padding: PSS, saltLength }))].map((by) => c.verify("sha256", data, { key: open, ...by }, signature)); });
  T(`options ${name} ec`, () => { const signature = c.sign("sha256", data, { key: p256, ...options }); return [{}, { dsaEncoding: "ieee-p1363" }].map((by) => c.verify("sha256", data, { key: p256, ...by }, signature)); });
  T(`options ${name} ed`, () => c.verify(null, data, { key: ed, ...options }, c.sign(null, data, { key: ed, ...options })));
  T(`options ${name} verify`, () => c.verify("sha256", data, { key: open, ...options }, Buffer.alloc(256)));
}

// What is given wrongly.
T("sign", () => c.sign("sha256", "data", rsa).length);
T("sign", () => c.sign("sha256", new Uint16Array([1, 2]).buffer, rsa).length);
for (const args of [[1], [data], [data, null], [data, open], [data, "x"], [data, secret], [data, {}], [data, rsa, 1], [data, EC]]) T("sign", () => c.sign("sha256", ...args));
for (const args of [[1, rsa, data], [data, open], [data, open, "x"], [data, open, data], [data, p256, data], [data, secret, data], [data, null, data], [data, open, data, 1], [data, open, Buffer.alloc(256, 255)]]) T("verify", () => c.verify("sha256", ...args));
T("verify", () => c.verify(null, data, ed, data));
for (const name of ["createSign", "createVerify"]) for (const algorithm of [undefined, null, 1, "nope", "", "SHA256"]) T(name, () => c[name](algorithm).constructor.name);
const S = () => c.createSign("sha256"), V = () => c.createVerify("sha256");
T("Sign", () => S().sign());
T("Sign", () => S().sign(open));
T("Sign", () => S().sign(ed));
T("Sign", () => { const sign = S(); sign.sign(rsa); return sign.sign(rsa); });
T("Sign", () => { const sign = S(); sign.sign(rsa); return sign.update("a"); });
T("Sign", () => { const sign = S(); try { sign.sign("x"); } catch { } return sign.sign(rsa).length; });
T("Sign", () => S().update(1));
T("Sign", () => S().update("a", "hex"));
T("Sign", () => S().update("64617461", "hex").sign(rsa, "hex") === c.sign("sha256", data, rsa).toString("hex"));
T("Sign", () => ["buffer", undefined, "base64"].map((encoding) => typeof S().sign(rsa, encoding)));
T("Sign", () => S().sign(rsa, "nope"));
T("Sign", () => S().update(data).sign(jwk(RSA), "base64"));
T("Verify", () => V().verify());
T("Verify", () => V().verify(open));
T("Verify", () => V().verify(ed, ""));
T("Verify", () => [V().verify(open, "zz", "hex"), V().verify(open, ""), V().verify(rsa, data)]);
T("Verify", () => { const verify = V(); verify.verify(open, ""); return verify.verify(open, ""); });
T("classes", () => [c.Sign("sha256") instanceof c.Sign, new c.Verify("sha256") instanceof require("stream").Writable, Object.getOwnPropertyNames(c.Sign.prototype), Object.getOwnPropertyNames(c.Verify.prototype)]);

(async () => {
  const later = (name, ...args) => new Promise((done) => {
    let now = true;
    const end = (error, value) => done(console.log(name, now, error && [error.name, error.message], value?.length ?? value));
    try { console.log(name, c[name](...args, end)); } catch (e) { done(console.log(name, "!", e.name, e.code, e.message)); }
    now = false;
  });
  await later("sign", "sha256", data, rsa);
  await later("sign", "blake2b512", data, rsa);
  await later("sign", "nope", data, rsa);
  await later("sign", "sha256", data, "bad");
  await later("verify", null, data, ed, data);
  await later("verify", "sha256", data, open, c.sign("sha256", data, rsa));
  const sign = S();
  sign.write("da");
  sign.end("ta");
  sign.on("finish", () => console.log("stream", c.verify("sha256", data, open, sign.sign(rsa))));
})();
