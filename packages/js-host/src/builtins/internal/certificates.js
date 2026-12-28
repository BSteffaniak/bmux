// What Node's `tls` tells of certificates, read from their DER.
(function (natives, require) {
  "use strict";
  const NAMES = {
    __proto__: null,
    "2.5.4.3": "CN", "2.5.4.4": "SN", "2.5.4.5": "serialNumber", "2.5.4.6": "C", "2.5.4.7": "L", "2.5.4.8": "ST", "2.5.4.9": "street", "2.5.4.10": "O", "2.5.4.11": "OU",
    "2.5.4.12": "title", "2.5.4.42": "GN", "2.5.4.15": "businessCategory", "2.5.4.17": "postalCode",
    "1.2.840.113549.1.9.1": "emailAddress", "0.9.2342.19200300.100.1.25": "DC", "0.9.2342.19200300.100.1.1": "UID",
  };
  const MONTHS = "Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec".split(" ");
  const CONSTRUCTED = 0x20;

  // `[tag, content, whole]` of each element of `bytes`. What is cut off throws.
  function elements(bytes) {
    const all = [];
    let at = 0;
    while (at < bytes.length) {
      const start = at, tag = bytes[at++];
      let length = bytes[at++];
      if (length >= 0x80) {
        let size = length & 0x7f;
        length = 0;
        while (size-- > 0) length = length * 256 + bytes[at++];
      }
      if (!(at + length <= bytes.length)) throw new RangeError("The certificate is cut off");
      all.push([tag, bytes.subarray(at, at + length), bytes.subarray(start, at + length)]);
      at += length;
    }
    return all;
  }

  function identifier(bytes) {
    const parts = [];
    let part = 0;
    for (const byte of bytes) {
      part = part * 128 + (byte & 0x7f);
      if (byte < 0x80) {
        if (parts.length === 0) parts.push(Math.min(Math.trunc(part / 40), 2), part - 40 * Math.min(Math.trunc(part / 40), 2));
        else parts.push(part);
        part = 0;
      }
    }
    return parts.join(".");
  }

  function string(tag, bytes) {
    if (tag === 0x1e) return Buffer.from(bytes).swap16().toString("utf16le");
    return Buffer.from(bytes).toString(tag === 0x0c ? "utf8" : "latin1");
  }

  function subject(bytes) {
    const name = { __proto__: null };
    for (const [, set] of elements(bytes)) {
      for (const [, pair] of elements(set)) {
        const [[, id], [tag, value]] = elements(pair);
        const key = NAMES[identifier(id)] ?? identifier(id), text = string(tag, value);
        if (key in name) name[key] = [].concat(name[key], text);
        else name[key] = text;
      }
    }
    return name;
  }

  function time([tag, bytes]) {
    let text = string(0, bytes);
    if (tag === 0x17) text = (text.slice(0, 2) < "50" ? "20" : "19") + text;
    const [, year, month, day, hours, minutes, seconds] = /^(\d{4})(\d\d)(\d\d)(\d\d)(\d\d)(\d\d)Z$/.exec(text);
    return `${MONTHS[month - 1]} ${String(+day).padStart(2)} ${hours}:${minutes}:${seconds} ${year} GMT`;
  }

  function address(bytes) {
    if (bytes.length === 4) return bytes.join(".");
    const parts = [];
    for (let at = 0; at < bytes.length; at += 2) parts.push((bytes[at] * 256 + bytes[at + 1]).toString(16).toUpperCase());
    return parts.join(":");
  }

  // A value that could pass for more than one is put in quotes.
  const quoted = (text) => (/[",\\\0-\x1f\x7f]/.test(text) ? JSON.stringify(text) : text);

  function alternatives(bytes) {
    const [[, names]] = elements(bytes);
    const all = [];
    for (const [tag, value] of elements(names)) {
      if (tag === 0x82) all.push(`DNS:${quoted(string(0, value))}`);
      else if (tag === 0x81) all.push(`email:${quoted(string(0, value))}`);
      else if (tag === 0x86) all.push(`URI:${quoted(string(0, value))}`);
      else if (tag === 0x87) all.push(`IP Address:${address(value)}`);
      else if (tag === (0x84 | CONSTRUCTED)) all.push("DirName:<unsupported>");
      else all.push("othername:<unsupported>");
    }
    return all.join(", ");
  }

  const hexadecimal = (bytes) => Buffer.from(bytes).toString("hex").toUpperCase();
  function fingerprint(algorithm, raw) {
    return require("crypto").createHash(algorithm).update(raw).digest("hex").toUpperCase().replace(/..(?!$)/g, "$&:");
  }

  // Node's object for a certificate. (What others send may be none. That is no error of the script.)
  function describe(raw) {
    raw = Buffer.from(raw);
    try {
      return parsed(raw);
    } catch {
      return { subject: {}, issuer: {}, raw };
    }
  }
  function parsed(raw) {
    const [[, whole]] = elements(raw);
    const [[, signed]] = elements(whole);
    const fields = elements(signed);
    if (fields[0][0] === 0xa0) fields.shift();
    const [[, serial], , [, issuer], [, validity], [, owner], , ...rest] = fields;
    const certificate = { subject: subject(owner), issuer: subject(issuer), subjectaltname: undefined, ca: false };
    const extensions = rest.find(([tag]) => tag === 0xa3);
    if (extensions) {
      const [[, list]] = elements(extensions[1]);
      for (const [, extension] of elements(list)) {
        const parts = elements(extension), id = identifier(parts[0][1]), value = parts[parts.length - 1][1];
        if (id === "2.5.29.17") certificate.subjectaltname = alternatives(value);
        else if (id === "2.5.29.19") certificate.ca = elements(elements(value)[0][1]).some(([tag, is]) => tag === 1 && is[0] !== 0);
      }
    }
    if (certificate.subjectaltname === undefined) delete certificate.subjectaltname;
    const [from, to] = elements(validity);
    Object.assign(certificate, {
      valid_from: time(from), valid_to: time(to),
      fingerprint: fingerprint("sha1", raw), fingerprint256: fingerprint("sha256", raw), fingerprint512: fingerprint("sha512", raw),
      serialNumber: hexadecimal(serial).replace(/^00(?=.)/, ""), raw,
    });
    return certificate;
  }

  // The first of `chain`; with `detailed`, those that signed it are in it.
  function certificate(chain, detailed) {
    if (chain.length === 0) return {};
    if (!detailed) return describe(chain[0]);
    const all = chain.map(describe);
    all.forEach((one, at) => { if (all[at + 1]) one.issuerCertificate = all[at + 1]; });
    const last = all[all.length - 1];
    if (JSON.stringify(last.subject) === JSON.stringify(last.issuer)) last.issuerCertificate = last;
    return all[0];
  }

  return { certificate };
})
