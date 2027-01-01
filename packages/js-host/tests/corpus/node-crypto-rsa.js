// Encryption with RSA. What is encrypted is random: only whether it can be read again is shown.
const c = require("node:crypto");
const { inspect } = require("util");
const T = (name, act) => {
  try { console.log(name, inspect(act(), { breakLength: Infinity })); } catch (e) { console.log(name, "!", e.name, e.code, e.message, e.library ?? "", e.reason ?? "", e.opensslErrorStack ?? ""); }
  // In Node what went wrong before would be told by what comes next.
  try { c.createPrivateKey("x"); } catch { }
};
// The example of RFC 7520, 3.4, and another kind of key.
const RSA = {"kty": "RSA", "n": "n4EPtAOCc9AlkeQHPzHStgAbgs7bTZLwUBZdR8_KuKPEHLd4rHVTeT-O-XV2jRojdNhxJWTDvNd7nqQ0VEiZQHz_AJmSCpMaJMRBSFKrKb2wqVwGU_NsYOYL-QtiWN2lbzcEe6XC0dApr5ydQLrHqkHHig3RBordaZ6Aj-oBHqFEHYpPe7Tpe-OfVfHd1E6cS6M1FZcD1NNLYD5lFHpPI9bTwJlsde3uhGqC0ZCuEHg8lhzwOHrtIQbS0FVbb9k3-tVTU4fg_3L_vniUFAKwuCLqKnS2BYwdq_mzSnbLY7h_qixoR7jig3__kRhuaxwUkRz5iaiQkqgc5gHdrNP5zw", "e": "AQAB", "d": "bWUC9B-EFRIo8kpGfh0ZuyGPvMNKvYWNtB_ikiH9k20eT-O1q_I78eiZkpXxXQ0UTEs2LsNRS-8uJbvQ-A1irkwMSMkK1J3XTGgdrhCku9gRldY7sNA_AKZGh-Q661_42rINLRCe8W-nZ34ui_qOfkLnK9QWDDqpaIsA-bMwWWSDFu2MUBYwkHTMEzLYGqOe04noqeq1hExBTHBOBdkMXiuFhUq1BU6l-DqEiWxqg82sXt2h-LMnT3046AOYJoRioz75tSUQfGCshWTBnP5uDjd18kKhyv07lhfSJdrPdM5Plyl21hsFf4L_mHCuoFau7gdsPfHPxxjVOcOpBrQzwQ", "p": "3Slxg_DwTXJcb6095RoXygQCAZ5RnAvZlno1yhHtnUex_fp7AZ_9nRaO7HX_-SFfGQeutao2TDjDAWU4Vupk8rw9JR0AzZ0N2fvuIAmr_WCsmGpeNqQnev1T7IyEsnh8UMt-n5CafhkikzhEsrmndH6LxOrvRJlsPp6Zv8bUq0k", "q": "uKE2dh-cTf6ERF4k4e_jy78GfPYUIaUyoSSJuBzp3Cubk3OCqs6grT8bR_cu0Dm1MZwWmtdqDyI95HrUeq3MP15vMMON8lHTeZu2lmKvwqW7anV5UzhM1iZ7z4yMkuUwFWoBvyY898EXvRD-hdqRxHlSqAZ192zB3pVFJ0s7pFc", "dp": "B8PVvXkvJrj2L-GYQ7v3y9r6Kw5g9SahXBwsWUzp19TVlgI-YV85q1NIb1rxQtD-IsXXR3-TanevuRPRt5OBOdiMGQp8pbt26gljYfKU_E9xn-RULHz0-ed9E9gXLKD4VGngpz-PfQ_q29pk5xWHoJp009Qf1HvChixRX59ehik", "dq": "CLDmDGduhylc9o7r84rEUVn7pzQ6PF83Y-iBZx5NT-TpnOZKF1pErAMVeKzFEl41DlHHqqBLSM0W1sOFbwTxYWZDm6sI6og5iTbwQGIC3gnJKbi_7k_vJgGHwHxgPaX2PnvP-zyEkDERuf-ry4c_Z11Cq9AqC2yeL6kdKT1cYF8", "qi": "3PiqvXQN0zwMeE-sBvZgi289XP9XCQF3VWqPzMKnIgQp7_Tugo6-NZBKCQsMf3HaEGBjTVJs_jcK8-TRXvaKe-7ZMaQj8VfBdYkssbu0NKDDhjJ-GtiseaDVWt7dcH0cfwxgFUHpQh7FoCrjFJ6h6ZEpMF6xmujs4qMpPz8aaI4"};
const key = c.createPrivateKey({ key: RSA, format: "jwk" }), open = c.createPublicKey(key);
const ec = c.createPrivateKey({ key: {"kty": "EC", "crv": "P-521", "x": "AHKZLLOsCOzz5cY97ewNUajB957y-C-U88c3v13nmGZx6sYl_oJXu9A5RkTKqjqvjyekWF-7ytDyRXYgCF5cj0Kt", "y": "AdymlHvOiLxXkEhayXQnNCvDX4h9htZaCJN34kfmC6pV5OhQHiraVySsUdaQkAgDPrwQrJmbnX9cwlGfP-HqHZR1", "d": "AAhRON2r9cqXX1hg-RoI6R1tX5p2rUAYdmpHZoC1XNM56KtscrX6zbKipQrCW9CGZH3T4ubpnoTKLDYJ_fF3_rJt"}, format: "jwk" });
const data = Buffer.from("hello");
const seal = (options, text = data) => c.publicEncrypt({ key: open, ...options }, text), unseal = (options, text) => c.privateDecrypt({ key, ...options }, text);

// By Node, always the same.
const SEALED = {
  pkcs1: "OFJ2qNX71x+X7YQaGR21zlCDqWQ5tg1YaPWncl/scJy3mZtLe1giGiuvCYcP70NC4j6vcJu12SYUMoTTilNmhFcPDRe5vUj7MathPf2/SX8bZIAz0Vofg8sDuumGdXqMmfKsy2Zr+0xAPOZEWq8ljWx8ydIZitAL3PKMeCEGLk2w6CdgsM6HKcCBNCzkf1+DxGB7NoN2h27MCdBaBi3FnpV4di/BVVt7GaTlLcGky6CHJ8JzdrHtK0X1HaPUg86xBXlAPZxcoFqigIHJHSKL31pko2Lw/dpkmbMfmGiTu11QzPNmgsH39C/16UtUgWYh0W3MYOyiSSD3nlLsgbsQOA==", oaep: "VUELhZxiXpMMDzCPPDzEYpWdWR932ubcnaTIa6MYr5SWi0HRZkt1Ye+t5BmvD0U9Htiq/yOoZPCJ8nyRMjWnCbk3JflXXNjnh6CHvSvnPEdIE7xoULan860EfCeATWxQzu+o+uTo21JP/3Gu7ARXDlw3YGWEnI2bbgjiPHFZPxz7y9k8SgkPjNzwK2nDFeLshjj9Z0pq8AxKcSS2DezTN3GrHuZk2d0T2I5q8Q9jCqpyv2FHY9Xh2wa+vetqVb6Vr7+8fsHV4QgMaLMnIW/eXTOf/hDH8FXLMiQiBO3+yxxmK3I0U9rGoOS9cUYrY0nkeZUD63rnGKWPVg0oW/iE6w==", sha256: "CCouutZylcfcjtILOqctXvCYuBCx4FerAG9WNXWvT79SG08pKEO3RhiJVp8o5NJ6HIWUXi9bt5D60a/PQWqp0emsu9d+HFQATxU/NU787pbC4dbrG/2zGRdSwWCDqIxkBgY8J8V977gAaqA8E1cH01epasqMdjUxhCuczNXsUrZW+bpcFNbiWMyyPEnDsc2psQDGaJL1Lqn6ok229zZav44wTrczeU6SkSQJb8mfJBDZuvmUY7pujp/J/Qc4qzYZKviKQwoaHnrXAAia4fDWHRw+sl66oS52eTUKBgpG4+Yaztzy2NgurJfiKOThV+DQKHcdPLMmlxWuyoo7/VC7Ow==", label: "ba44bas+z/he5NbqmNbUFJ2/0oUd1E12YRSetNY/FVHN33scS7YgRKvCPK1QAkea7jBYwahNSHRykjnRfoOPZ1mwaJhPuHF9Sm3358uG7HmFNBamuuxo3/mrkTlyONW7I0dXyxmz1q3j5oUXHq4t5hSBoEzCOh6W5aS0g9lE1oJwK3z/QK8cFg69NTsTmgUMesPq/mrobAXMvRuVr7wdiM26qX6Mh3dKeOM4bzow+J3jLSLOq76xlzrwi4ENe9I3ICB7MqX5gGIirivKH9sMGQcZVQA5M2ci8Qbrs+XM9OzFXhfQVhkRtmJeT9cYPfZkShfR2wxzSCidcveOp/gQDQ==",
};
const WAYS = { pkcs1: { padding: 1 }, oaep: {}, sha256: { oaepHash: "sha256" }, label: { oaepHash: "sha512", oaepLabel: Buffer.from("label") } };
for (const [name, text] of Object.entries(SEALED)) T(`by Node ${name}`, () => unseal(WAYS[name], Buffer.from(text, "base64")).toString());

for (const options of [{}, { padding: 1 }, { padding: 4 }, { padding: 5 }, { padding: 99 }, { padding: 0 }, { padding: undefined }, { padding: "a" }, ...["sha1", "sha256", "SHA512", "md5", "sha3-256", "blake2b512", "blake2s256", "nope", "shake128", 1].map((oaepHash) => ({ oaepHash })), ...[data, "x", "", Buffer.alloc(0), 1].map((oaepLabel) => ({ oaepLabel })), { padding: 1, oaepHash: "sha256" }]) {
  T(inspect(options), () => { const text = seal(options); return [text.length, unseal(options, text).toString(), seal(options).equals(text)]; });
}
for (const [options, most] of [[{}, 214], [{ padding: 1 }, 245], [{ oaepHash: "sha256" }, 190], [{ oaepHash: "sha512" }, 126]]) for (const size of [0, most, most + 1, 300]) {
  T(`${size} ${inspect(options)}`, () => unseal(options, seal(options, Buffer.alloc(size, 1))).equals(Buffer.alloc(size, 1)));
}

// What was not encrypted like this.
const wrong = [Buffer.alloc(256, 1), Buffer.alloc(3), Buffer.alloc(300), Buffer.alloc(256, 255), Buffer.alloc(0), Buffer.alloc(255, 1), Buffer.from(RSA.n, "base64url")];
for (const options of [{}, { padding: 1 }]) for (const text of wrong) T(`${text.length} ${text[0]} ${inspect(options)}`, () => unseal(options, text).toString("hex"));
T("with another label", () => unseal({ oaepLabel: "a" }, seal({})));
T("with another hash", () => unseal({ oaepHash: "sha256" }, seal({})));
// With the padding of PKCS #1 1.5 nobody is told: there is a text, which is always the same. These
// are the answers of OpenSSL.
for (let i = 0; i < 60; i++) {
  const text = Buffer.concat(Array.from({ length: 8 }, (_, j) => c.createHash("sha256").update(`${i} ${j}`).digest()));
  text[0] &= 0x7f;
  T(`guess ${i}`, () => { const made = unseal({ padding: 1 }, text); return [made.length, made.toString("base64").slice(0, 60)]; });
}
T("the other padding", () => { const text = Buffer.from(SEALED.oaep, "base64"); return unseal({ padding: 1 }, text).toString("hex"); });

// What is given.
T("text", () => c.privateDecrypt(key, c.publicEncrypt(open, "hello")).toString());
T("with the private key", () => c.privateDecrypt(key, c.publicEncrypt(key, data)).toString());
T("encoding", () => unseal({}, c.publicEncrypt({ key: open, encoding: "hex" }, "68656c6c6f")).toString());
T("encoding", () => unseal({ encoding: "base64" }, seal({}).toString("base64")).toString());
T("PEM", () => c.privateDecrypt(key.export({ type: "pkcs1", format: "pem" }), c.publicEncrypt(open.export({ type: "spki", format: "pem" }), data)).toString());
T("JWK", () => c.privateDecrypt({ key: RSA, format: "jwk" }, c.publicEncrypt({ key: RSA, format: "jwk" }, new Uint8Array(data).buffer)).toString());
T("another kind", () => c.publicEncrypt(ec, data));
T("another kind", () => c.privateDecrypt(ec, data));
T("a public key", () => c.privateDecrypt(open, data));
T("a secret key", () => c.publicEncrypt(c.createSecretKey(data), data));
T("no key", () => c.publicEncrypt(undefined, data));
for (const value of [undefined, 1, null]) T(`no data ${value}`, () => c.publicEncrypt(open, value));
