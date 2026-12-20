// Crypto: integer kernels in the style of Octane's crypto (RSA over jsbn
// arrays) written for this harness: SHA-256 over a byte buffer, RC4 key
// stream, and multi-precision modular exponentiation on arrays of 14-bit
// digits (schoolbook multiply plus shift-subtract reduction).
(function () {
  var K = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2
  ];

  function sha256(bytes) {
    var h0 = 0x6a09e667, h1 = 0xbb67ae85, h2 = 0x3c6ef372, h3 = 0xa54ff53a,
      h4 = 0x510e527f, h5 = 0x9b05688c, h6 = 0x1f83d9ab, h7 = 0x5be0cd19;
    var len = bytes.length;
    var total = ((len + 9 + 63) >> 6) << 6;
    var msg = new Array(total);
    for (var i = 0; i < total; i++) msg[i] = i < len ? bytes[i] : 0;
    msg[len] = 0x80;
    var bits = len * 8;
    msg[total - 1] = bits & 0xff;
    msg[total - 2] = (bits >>> 8) & 0xff;
    msg[total - 3] = (bits >>> 16) & 0xff;
    msg[total - 4] = (bits >>> 24) & 0xff;
    var w = new Array(64);
    for (var off = 0; off < total; off += 64) {
      for (var t = 0; t < 16; t++) {
        var j = off + t * 4;
        w[t] = (msg[j] << 24) | (msg[j + 1] << 16) | (msg[j + 2] << 8) | msg[j + 3];
      }
      for (var t = 16; t < 64; t++) {
        var x = w[t - 15], y = w[t - 2];
        var s0 = ((x >>> 7) | (x << 25)) ^ ((x >>> 18) | (x << 14)) ^ (x >>> 3);
        var s1 = ((y >>> 17) | (y << 15)) ^ ((y >>> 19) | (y << 13)) ^ (y >>> 10);
        w[t] = (w[t - 16] + s0 + w[t - 7] + s1) | 0;
      }
      var a = h0, b = h1, c = h2, d = h3, e = h4, f = h5, g = h6, h = h7;
      for (var t = 0; t < 64; t++) {
        var S1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
        var ch = (e & f) ^ (~e & g);
        var t1 = (h + S1 + ch + K[t] + w[t]) | 0;
        var S0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
        var maj = (a & b) ^ (a & c) ^ (b & c);
        var t2 = (S0 + maj) | 0;
        h = g; g = f; f = e; e = (d + t1) | 0;
        d = c; c = b; b = a; a = (t1 + t2) | 0;
      }
      h0 = (h0 + a) | 0; h1 = (h1 + b) | 0; h2 = (h2 + c) | 0; h3 = (h3 + d) | 0;
      h4 = (h4 + e) | 0; h5 = (h5 + f) | 0; h6 = (h6 + g) | 0; h7 = (h7 + h) | 0;
    }
    var out = '';
    var hs = [h0, h1, h2, h3, h4, h5, h6, h7];
    for (var i = 0; i < 8; i++) out += ('00000000' + (hs[i] >>> 0).toString(16)).slice(-8);
    return out;
  }

  function rc4(key, n) {
    var s = new Array(256);
    for (var i = 0; i < 256; i++) s[i] = i;
    var j = 0;
    for (var i = 0; i < 256; i++) {
      j = (j + s[i] + key.charCodeAt(i % key.length)) & 255;
      var tmp = s[i]; s[i] = s[j]; s[j] = tmp;
    }
    var out = new Array(n);
    var i = 0;
    j = 0;
    for (var k = 0; k < n; k++) {
      i = (i + 1) & 255;
      j = (j + s[i]) & 255;
      var tmp = s[i]; s[i] = s[j]; s[j] = tmp;
      out[k] = s[(s[i] + s[j]) & 255];
    }
    return out;
  }

  // Multi-precision numbers: little-endian arrays of 14-bit digits.
  var DB = 14, DV = 1 << DB, DM = DV - 1;

  function fromHex(hex) {
    var r = [], acc = 0, bits = 0;
    for (var i = hex.length - 1; i >= 0; i--) {
      acc |= parseInt(hex.charAt(i), 16) << bits;
      bits += 4;
      if (bits >= DB) {
        r.push(acc & DM);
        acc >>= DB;
        bits -= DB;
      }
    }
    if (bits > 0) r.push(acc);
    return trim(r);
  }
  function trim(a) {
    while (a.length > 1 && a[a.length - 1] == 0) a.pop();
    return a;
  }
  function compare(a, b) {
    if (a.length != b.length) return a.length - b.length;
    for (var i = a.length - 1; i >= 0; i--) if (a[i] != b[i]) return a[i] - b[i];
    return 0;
  }
  function mul(a, b) {
    var r = new Array(a.length + b.length);
    for (var i = 0; i < r.length; i++) r[i] = 0;
    for (var i = 0; i < a.length; i++) {
      var c = 0, x = a[i];
      for (var j = 0; j < b.length; j++) {
        var v = r[i + j] + x * b[j] + c;
        r[i + j] = v & DM;
        c = Math.floor(v / DV);
      }
      r[i + b.length] += c;
    }
    return trim(r);
  }
  function shiftLeft(a, n) {
    var ds = Math.floor(n / DB), bs = n % DB;
    var r = new Array(a.length + ds + 1);
    for (var i = 0; i < r.length; i++) r[i] = 0;
    for (var i = 0; i < a.length; i++) {
      var v = a[i] << bs;
      r[i + ds] |= v & DM;
      r[i + ds + 1] |= v >> DB;
    }
    return trim(r);
  }
  function sub(a, b) {
    var r = a.slice(), borrow = 0;
    for (var i = 0; i < r.length; i++) {
      var v = r[i] - (i < b.length ? b[i] : 0) - borrow;
      if (v < 0) { v += DV; borrow = 1; } else borrow = 0;
      r[i] = v;
    }
    return trim(r);
  }
  function bitLength(a) {
    var top = a[a.length - 1], n = 0;
    while (top > 0) { n++; top >>= 1; }
    return (a.length - 1) * DB + n;
  }
  function mod(a, m) {
    var r = a;
    var mb = bitLength(m);
    while (compare(r, m) >= 0) {
      var shift = bitLength(r) - mb;
      var t = shiftLeft(m, shift);
      if (compare(t, r) > 0) t = shiftLeft(m, shift - 1);
      r = sub(r, t);
    }
    return r;
  }
  function modPow(base, exp, m) {
    var result = [1];
    var b = mod(base, m);
    for (var i = 0; i < exp.length; i++) {
      var digit = exp[i];
      for (var bit = 0; bit < DB; bit++) {
        if (digit & 1) result = mod(mul(result, b), m);
        b = mod(mul(b, b), m);
        digit >>= 1;
      }
    }
    return result;
  }
  function toHex(a) {
    var s = '';
    for (var i = a.length - 1; i >= 0; i--) s += ('0000' + a[i].toString(16)).slice(-4);
    return s;
  }

  var text = '';
  for (var i = 0; i < 200; i++) text += 'The quick brown fox jumps over the lazy dog ' + i + '. ';
  var bytes = [];
  for (var i = 0; i < text.length; i++) bytes.push(text.charCodeAt(i) & 0xff);

  var digest = '';
  for (var round = 0; round < 6; round++) digest = sha256(bytes.concat(rc4('key' + round, 64)));

  var modulus = fromHex('c4f8e9e15dcadf2b96c763d981006a644ffb4415030a16ed1283883340f2aa0e2be2be8fa60' +
    '1150f1974c5b3a8f3c2a1e2d8a1f0b8b3a9d93ff6c1d2a5b1e0c71d3');
  var base = fromHex('48656c6c6f2c20746865726521204f63746176652d7374796c65206b65726e656c73');
  var exponent = fromHex('10001');
  var cipher = base;
  for (var round = 0; round < 4; round++) cipher = modPow(cipher, exponent, modulus);

  return digest.slice(0, 16) + ':' + toHex(cipher).slice(0, 16);
})();
