// ECDSA with hashes that are shorter and longer than the numbers of the curve: signatures of both
// programs, each checked by the other.
const c = require("node:crypto");

// The keys of RFC 6979, A.2, all for the message "sample".
const KEYS = {
  "P-256": {"kty":"EC","crv":"P-256","x":"YP7UuiVanTHJYet0xjVtaMBJuJI7Yfps5mliLmDyn7Y","y":"eQP-EAi4vJmkGunpVii8ZPLxsgwtfp9Rd6PClNRGIpk","d":"ya-p2EW6dRZrXCFXZ7HWk05Qw9s26JsSe4piKxIPZyE"},
  "P-384": {"kty":"EC","crv":"P-384","x":"7DpOQVtOGaRWhhgCn0J_pdqai8SukuAuBqrlKGswDGTe-PDqkFWGYGSiVFFUgLwT","y":"gBXZty19VyROqO-awMYhiWcIpZNn-d-59UyoSz8cnbEoiyMcOuDU_nNE_SUzJkcg","d":"a509rS4bjBwFsZh1tmWfTeI8O2Z78pe6mqR3QHhxN9iW1XJOTHCoJfhyyepg0u31"},
  "P-521": {"kty":"EC","crv":"P-521","x":"AYlFUNB4WTLgDqojtpTyE_jDEh-G3JegTlpxZ9tOW803ESPUbkXba11TcKfyD7YzFV04_6FtK9dh3KxHS5ovUCOk","y":"AEkxAclizU0v3feCKF5kWEE5wvkbR_h_-CNU1mMPdGoooNsldBtbNKgoAIsirMI_kk-q-9TTP4HqZpVt_qor_fz1","d":"APrQbapiujsl0vtAEz2nVyBd5n9bsAGP7oyG4baMfnXKqJbrMvH0fHCFWDam0W_MFGb22PvsZ9uJ7AwIsOmWuDU4"},
};
const BY_NODE = {
  "P-256 md5": "FyiVspgdBnaHHhW7nv8rUIak_BvVGPfAW14M_vgIJL9XoeYsreRwcUkkqBvhZHrvKvAGFb_GLsFkVPUfFz-bFA",
  "P-256 sha1": "esGRBAq__dAJhs22FESoqqJIGVJoLzAUC7d5_3c-U_qSt6u1QT1mf2fyjE1kTGNRwG5-XGK75UOxkFbutGTlUg",
  "P-256 sha256": "le4qFWoBqGV4NBBQmiltxC6e4DLPtPz96S9WyyTQqz4mH66kRiXUD_Zsdf3870G83I4z7R3z47BsOaiOm5_NvA",
  "P-256 sha512": "cES9kMQW_VC-CnbFxqCoQQIxz4ZywIl-BYi-L5nTj2WJqcNPgysR1VfxUTD4keeg29B8r1KA6hrykohU9vXdfg",
  "P-384 md5": "QmMB0pJ9AsAuH__BeoVY5E_Nut93s0RXHSK2ZY9Q5z_V1YQ4nHaHaq6e01Iqgcrg7WsVjIuPBXlrDgVcVH0GqH4MgK0shOO7gyavevHWjB1pP3Je8iygHyqAbhiiXRRG",
  "P-384 sha1": "ln8aWG6cvV9KzXaOg9IMWmgYCnUxugqMKxrWKe80FNcIbwwVAzL3OJVmgzoJDgixf4ycUfKRDfsvCC7FO-uNajePLu0UNmi0HCrC-OCqgQfdvDRQ_ncmp4E8sg65-nr_",
  "P-384 sha256": "An34Ih2u_Qjts70AxiXFqSvKWRc5JKgNDtNmNl72wVHh71afD1Vb6EB5J_2O7-OZ0cedUso317Acvh-RSwHbapYQjVWaRbEr_Dowfx8BXW4xFHODJMeDZpHRazb3UU4_",
  "P-384 sha512": "FqpJHEY_dbzDelHhVobcY34CMNlRTBhDJ5QcE84t1FuezFSRIHN3IipimoDHBBLKPfeK6FHLn2imZXHAvbHmmxJka26zrfOpj6lwX_MxdyxtngqG1mCb-fFQFnSYK2XC",
  "P-521 md5": "AYaLO4qBDPNuZs_MoU87nNz2Y7YglvkknH5t7Lmv0tql5jQlA-AUq-Ab0O3XGd91NiNBvFj_g4tuRbauf7jj5YSFAc8VAU1mKT4vHCSaxf_J58L6RLo3PmmSwabKdtBC4YhgKQM7o-XLkRIu6QW_o6zIixTKTprmbwsKgGHGGi70WqhR",
  "P-521 sha1": "ASAS2LPDCH0VOLZEdQzl5t0SH8UL4hS5Y2_hENufrWPnP5vT0nasY6ylkogZqPbtVEY8hloMw2oaAH2q3K9PPrcEAKEgkxCzCFkEqXolaPUNYPTqIIMIUFXK40lvjBYe7xxw1Im_ZskP5RbQsOAqhcGXdMpQM1EOiADRJPcAlvqZQk-S",
  "P-521 sha256": "AbjOjX3V6z320ZM0fche1p46ikq5yWJSUYGadmvnwQs2oG_DkydOLY2drmQosp4eo0VwD5IUBDrpowAWGLmFtAxaAblb_rTSs2tpGcmkWZns6VbzpD44GncIyfn5Jt67SjqYllofEPkODwyqmCAotX9WQcTZKjRquJlLRY3gzcnPnPwJ",
  "P-521 sha512": "Adkw7sDwIVVLuqMboZeBfdjpCX0XV76wyWmjBVjxVZKv3MBMytSDcVaWhwv2NnRWSibay2Rj_AM-K3yy4c72AGL3AYiCZLnfkThhvgmf5VMuc_sZeD6k5nDvtx9ELky9OBbv7WHdzfrdWoA2tDyNKzEJ_7ocNp9E4lm30O1WxpqbnysL",
};
// Always the same, so that whoever records this file checks them with Node.
const BY_BMUX = {
  "P-256 md5": "--LHiaeeBqVG3_C6_wTE9NTu1Hv_BKNvyEehnt5t-wPqfgRow8P5g3oL2-cT7jLOby-MqoszQ9keHKaMq-uQUw",
  "P-256 sha1": "PrjdwKwZUPC5KhRWMIvHhUOop2_ufjDLld2F7FySpqbZWbrpXAmJDjG4SNpqyytD54ylRYWJALZ3Q-82UAYe9g",
  "P-256 sha256": "79SLKqy2qP0RQN2c1F6B1p0sh3tWqvmRw00OqE6vNxb3yxyULWV8QdQ2x6G24p9l8-kA27mv9AZNxKsvhDrNqA",
  "P-256 sha512": "licF1hJkewSCLGBg8xJw9LTNcD9rqPwTCMKlYu5gD8CvcT3AsaFCNCIZig7bzjsJbyXI5H2AmIiA_0cuV5q2Hw",
  "P-384 md5": "_L5WU52200_YsvmVsnsPU2deOlxbXFCmQvZ1kytasJFcufqxvW7zY_KVmCxVycY-k05QGlYSI-hKQB3aFtCV4ERpcC0uEIEVSFW1BaMz53wzJTOp3btZqh5AkeB9G6BW",
  "P-384 sha1": "5SthX8F_cNnppvjVIrrHmNH6Mezbi_HbNG9tc-dB1H5UEfVac5XAbDZ5yzaZ8QZ5ZO8zJBvSGHbOazFCShajLM-cYqr0jsTpdWk5QYCmd0meFOoZGWWgJ4KEoY4IihDB",
  "P-384 sha256": "5FSlMaVnT9JNv5UD9zJ4LFDpPvD9GIpv5Brx8wyUUTMP8ibWHonLCxHmL9xQHnakYkPTVlDLoGXwpAAa0MpO8DFgZl6SN4FcG7KldhUERuViIiiYS4T0GCfbg5tr4TKt",
  "P-384 sha512": "G1g4Fol69lAB48s7OcNLbaHRog_aaEBoyj26RElGTHnKIxVKrv8Fg1bILjo9QtQXo7ncA-bfY8xVHrym6NY8J9fEEciFTnmUcCjjBuQGqAcn3R5vKb5-8NzBwTAek_wG",
  "P-521 md5": "AY2nvd69u-VhbO9posa1Y8xbGBKLxpBQu_njyYhKOJAIycZ4zBgZlkHQt0pgUr1s7f2LWAKU0L_PqFySdWUiESKQAfP8NqMovoXqJsfxieW1x2d5PC7ZYtZDUsvLn9NDNKaxuOW0Z6789MkbOiGOhG8T2oRoFdezlW-l7o9_-uXnxD-l",
  "P-521 sha1": "ARtZyRs6OTMCtgrxCW3HfBSZULwvSFQIPL4YVYYbgC8NlGlMU02aIdwQphd0PQK4tmHcANWubZqJGEJXPUAeKB4ZALmAhd5WtT_laYYdOKE_1wGzZl4XAd-puSBlZBpgrXwxR-UxS8nifX2W0_cYIl5PAehsiLsa4NT8yMJvQsPs6kms",
  "P-521 sha256": "AXEiarmGfTXuOBvqUUNirIA6ett7mRNtfxj9n4DUDAIN2toQ526sLfZqkBIGfZ5jkilV76uoFJvVxsBuTDNdcLgdAOi_UelD5mzu1qte1q2ROyKWlgrJX3GQ25YLuMOXuL55pN8EqZOgN3NrHuqxgzSXeQssO4uxlDThwgsyzJB36zD5",
  "P-521 sha512": "AMMo-vy9ed13hQNwxGMl2YfLUlVp-2PF07xTlQ5tTF8XTiWh7pAXtdRQYGrdFStTSTHX1OhFXMkfmxW_Bew243f6AGF8znz1BkgGxGf2eNO0CA1vHMUK8myiCUFzCCgbaK8oJiPqpj5bXAcj2LjDf_B3exog-Myx3MxDmX8e4ORNpKZ6",
};
const data = Buffer.from("sample"), other = Buffer.from("samplf");
for (const [name, signature] of [...Object.entries(BY_NODE), ...Object.entries(BY_BMUX)]) {
  const [curve, hash] = name.split(" "), bytes = Buffer.from(signature, "base64url");
  const key = c.createPrivateKey({ key: KEYS[curve], format: "jwk" }), open = c.createPublicKey(key);
  const by = { key: open, dsaEncoding: "ieee-p1363" };
  const own = ["der", "ieee-p1363"].map((dsaEncoding) => c.verify(hash, data, { key: open, dsaEncoding }, c.sign(hash, data, { key, dsaEncoding })));
  // Node makes another one each time.
  const made = c.sign(hash, data, { key, dsaEncoding: "ieee-p1363" }).toString("base64url");
  console.log(name, c.verify(hash, data, by, bytes), c.verify(hash, other, by, bytes), own, process.versions.bmux === undefined || made === BY_BMUX[name]);
}
