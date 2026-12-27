// `zlib`: what goes in comes out again, and options, errors, flushing and ends are Node's. The
// compressed bytes are up to the library, so none are shown.
const z = require("node:zlib"), { inspect, promisify } = require("util"), { createHash } = require("crypto"), c = z.constants;
const T = (n, f) => { try { console.log(n, inspect(f(), { breakLength: Infinity, depth: 1 })); } catch (e) { console.log(n, "!", e.name, e.code, e.errno, e.message, Object.keys(e).join()); } };

// Made by the libraries of Node.
const text = "The quick brown fox jumps over the lazy dog, because the information of the people is important. ".repeat(8) + Array.from({ length: 60 }, (_, i) => (i * 7919 % 101).toString(36)).join(" ");
const made = {
  "deflate1": "eAHtkluOwjAQBK9SB1itmGF53YMLOIkdHJJMcGwInH4jTsEHv9UqtdTq88VzK7G+UiV7jARb6MowzdjdJ/Ia9+71pLH2h8rXrsz+TeMYLA0uRxux8EaTt6n3xJk4TJayG/Mv52/Bd6LPf9EG2aGOAUlskSPaMCGFPVKhLTOycEI82nFHN9TIBR14olsCckVXQ9A9ERnRVflDT/TIDUUOaI0hmR3i0EBCHhyRBo0U5EWFtGjPgioe6VD7B8p0P7U=",
  "deflate6": "eJztjVuSgjAQAK/SB9jacsb1dQ8vECDBIDAYEkVPv5Sn8MPf7urq88VzK7G+UiV7jARb6MowzdjdJ/Kqe/d60lj7Q+VrV2b/pnEMlgaXo41YeKPJ29SvZiYOk6XsxvzL+Tv4Dj5/sEF2qGNAElvkiDZMSGGPVGjLjCycEI923NENNXJBB57oloBc0bUQdE9ERnRN/tATPXJDkQNaY0hmhzg0kJAHR6RBIwV5USEt2rOgikc61P4BynQ/tQ==",
  "deflate9": "eNrtjVuSgjAQAK/SB9jacsb1dQ8vECDBIDAYEkVPv5Sn8MPf7urq88VzK7G+UiV7jARb6MowzdjdJ/Kqe/d60lj7Q+VrV2b/pnEMlgaXo41YeKPJ29SvZiYOk6XsxvzL+Tv4Dj5/sEF2qGNAElvkiDZMSGGPVGjLjCycEI923NENNXJBB57oloBc0bUQdE9ERnRN/tATPXJDkQNaY0hmhzg0kJAHR6RBIwV5USEt2rOgikc61P4BynQ/tQ==",
  "brotli0": "C9IBAICqqqrq/3RluBsYhGrsl7sdLqpmoqZqpqqipipq2/9d9e+5t7pnVJe3MdwVLxYWFjY2VvUyozr48OHHYDAYx5msqsFgMBgMBnOoMyIVpVE4LLST7D3BD2XyhKOHeYetfGU4vrH1VBr4pArxhGjeBwuvAyzNpjeCeELIjmsyEjiDnWf4WiEukRAaQipcxWQZkcivX9wf2wfUN7RBgqr4hPqDXlCgOn6gLPSKBnXjH4qgN5zQH5ihPHTCA/0JB7VDFygF/YMAlaEb1Bf0PyLUAQ31Cz2DoQTfUAbaoUJd+INaoAM61AsLtUJH3NAaBLVB8w==",
  "brotli1": "C9IBAICqqqrq/3QluAcEOIvvl7sfLmpmamZqbmairmbmbu5ucA1uYaAYJhiQrB5sjHmGBnUefeS1pfpJVfwz0/rOsE15wd+xsPaRMfy+NN79UcU6bEukwKS59TKFNfmMt+PLcvQ8RtJCmrKXNczrPyf/hW0HdMYCEyoc0Q1ryGjjgiqsY0E7dxSxgTd2oEY9NvHFjrToiWUk7EJCM7agE3ZnRC8MXbEaRytnFLCWgj7cUIMlNvSjQh02smNGRAPmAw==",
  "brotli5": "G6QDAASSWDNld3zhk7LxL8wBoE5Oj3j3spZQJGkMmUQR5pLbGJ4hqJ5eRPGfJ3jeEo7d1pJ2O+XS9BPdmow/MDZ1cB7EXXahtTBZwhlsmqhyQdLGtZsPc8Nk4x964YAGjTzQF8f0aOGNQpwxoZ0fSnDJiv+IUI4bDvwgRRXukfCbArXgCT3xjxrDIPrgiA7NvFCAU0a08UUxLljQSYgyXLNjk6ASdw==",
  "brotli9": "G6QDAASSWDNld3zhk7LxL8wBoE5Oj3j3spZQJGkMmUQR5pLbGJ4hqJ5eRPGfJ3jeEo7d1pJ2O+XS9BPdmow/MDZ1cB7EXXahtTBZwhlsmqhyQdLGtZsPc8Nk4x964YAGjTzQF8f0aOGNQpwxoZ0fSnDJiv+IUI4bDvwgRRXukfCbArXgCT3xjxrDIPrgiA7NvFCAU0a08UUxLljQSYgyXLNjk6ASdw==",
  "brotli11": "G6QDgIzDuJlbfBpE03CMkGSWMeBIUxhkmL9al+pOP7FFvwGROz3AI3zH32oLMG0fSS5tAUsZKFxgY2wt8fUCd9oBr02iqn/BYR5AuIz9P8hvEOOzHFKvET/eyH8YwJsB10Qw4TsJ3I3Z6sUQbRy+PCX0boJJtE4+pcqwVpyn0TFzoPRGtoQ1WTxpgtXuw5HtXP4iTRi9hFCqJxY=",
  "large": "EVqQDgAyDuNmbvFpEE3DMUKSWcaAI01hkGH+al2qO/3EFv0GRO70AI/wHX+rLcC0fSS5tAUsZUDBBWyMrSW+XuBOO+C1SVT1LzjMAwiXsf8H+Q1ifJZD6jXixxv5DwN4M+CaCCZ8J4G7MVu9GKKNw5enhN5NMInWyadUGdaK8zQ6Zg6U3siWsCaLJ02w2n04sp3LX6QJo5cQSvXEAg=="
};
for (const [name, bytes] of Object.entries(made)) T(name, () => (name.startsWith("deflate") ? z.inflateSync : z.brotliDecompressSync)(Buffer.from(bytes, "base64")).toString() === text);
T("large", () => z.brotliDecompressSync(Buffer.from(made.large, "base64"), { params: { [c.BROTLI_DECODER_PARAM_LARGE_WINDOW]: 1 } }).toString() === text);
T("constants", () => [createHash("md5").update(JSON.stringify(c)).digest("hex"), c.Z_MAX_CHUNK, Object.getPrototypeOf(c)]);
T("codes", () => ({ ...z.codes }));

// More than one piece of the host, of what compresses well, somewhat and not at all.
let seed = 1;
const random = () => (seed = seed * 48271 % 2147483647) / 2147483647;
const datas = {
  zeros: Buffer.alloc(3e6),
  words: Buffer.from(Array.from({ length: 2e5 }, () => ["the", "fox", "über", "jumps", "42", "\n"][Math.floor(random() * 6)]).join(" ")),
  noise: Buffer.from(Array.from({ length: 7e5 }, () => random() * 256)),
};
const pairs = [["deflate", "inflate", [{}, { level: 0 }, { level: 1, strategy: c.Z_HUFFMAN_ONLY }, { level: 9, memLevel: 9, windowBits: 9 }]], ["gzip", "gunzip", [{}, { level: 3, strategy: c.Z_RLE }]], ["deflateRaw", "inflateRaw", [{ windowBits: 8 }, { strategy: c.Z_FIXED }]], ["gzip", "unzip", [{ memLevel: 1 }]], ["brotliCompress", "brotliDecompress", [0, 1, 2, 5, 9].map((q) => ({ params: { [c.BROTLI_PARAM_QUALITY]: q } }))]];
for (const [pack, unpack, all] of pairs) for (const options of all) for (const [name, data] of Object.entries(datas)) T(`${pack} ${name} ${inspect(options)}`, () => {
  const packed = z[pack + "Sync"](data, { ...options }), { windowBits } = options;
  return [z[unpack + "Sync"](packed, { windowBits: windowBits === 8 ? 9 : windowBits }).equals(data), packed.length < data.length / (name === "zeros" ? 50 : 2)];
});

const D=Buffer.from("hello hello hello hello");
for(const k of ["constants","codes","deflate","Deflate","crc32","createGzip"])T(k,()=>{const d={...Object.getOwnPropertyDescriptor(z,k)};if("value" in d)d.value=typeof d.value;return d});
T("frozen",()=>[Object.isFrozen(z.constants),Object.isFrozen(z.codes)]);
for(const o of [{level:10},{level:-2},{level:"1"},{level:NaN},{level:null},{windowBits:7},{windowBits:16},{windowBits:0},{windowBits:8},{memLevel:0},{memLevel:10},{strategy:5},{strategy:-1},{strategy:"x"},{chunkSize:63},{chunkSize:0},{chunkSize:"a"},{chunkSize:Infinity},{flush:6},{flush:-1},{flush:"a"},{finishFlush:7},{maxOutputLength:0},{maxOutputLength:1},{maxOutputLength:"a"},{dictionary:1},{dictionary:"abc"},{dictionary:Buffer.from("hello")},{dictionary:new Uint8Array([1])},{dictionary:new ArrayBuffer(2)},null,undefined,5,"a",{info:true}])
 for(const f of ["deflateSync","gzipSync","inflateSync"])T(f+" "+inspect(o),()=>{const r=z[f](f==="inflateSync"?z.deflateSync(D):D,o);return r.buffer&&r.engine?[Object.keys(r),r.engine.constructor.name,r.engine.bytesWritten]:f==="inflateSync"?r.length:z[f.replace("deflate","inflate").replace("gzip","gunzip")](r,o??{}).toString()});
for(const v of [undefined,null,1,{},[],new ArrayBuffer(3),new Uint16Array([1,2]),new DataView(new ArrayBuffer(3)),new SharedArrayBuffer(2),"é"])T("input "+inspect(v),()=>z.inflateRawSync(z.deflateRawSync(v)));
T("cb",()=>z.deflate(D));T("cb",()=>z.deflate(D,{}));T("cb",()=>z.deflate(1,()=>{}));T("cb",()=>z.deflate(D,{level:55},()=>{}));T("cbmax",()=>z.deflate(D,1,()=>{}));
const g=z.gzipSync(D),d=z.deflateSync(D),r=z.deflateRawSync(D);
for(const [n,b] of Object.entries({empty:Buffer.alloc(0),one:g.subarray(0,1),hdr:g.subarray(0,10),cut:g.subarray(0,-1),cutb:g.subarray(0,-9),bad:Buffer.from("garbage"),z0:Buffer.from([0x78]),z1:Buffer.from([0x78,0x9d]),dcut:d.subarray(0,-1),dsum:Buffer.concat([d.subarray(0,-1),Buffer.from([1])]),gsum:Buffer.concat([g.subarray(0,-5),Buffer.from([1,2,3,4,5])]),glen:Buffer.concat([g.subarray(0,-1),Buffer.from([1])]),
 two:Buffer.concat([g,g]),zeros:Buffer.concat([g,Buffer.alloc(10)]),zg:Buffer.concat([g,Buffer.alloc(3),g]),trail:Buffer.concat([g,Buffer.from("junkjunkjunk")]),trail1:Buffer.concat([g,Buffer.from([0x1f])]),trailhalf:Buffer.concat([g,g.subarray(0,15)]),dtrail:Buffer.concat([d,Buffer.from("junk")]),d2:Buffer.concat([d,d]),rtrail:Buffer.concat([r,Buffer.from("junk")]),rb:Buffer.from([7,7,7,7]),stored:Buffer.from([1,5,0,1,1]),d:d,g:g,r:r}))
 for(const f of ["gunzipSync","inflateSync","inflateRawSync","unzipSync"])T(n+" "+f,()=>z[f](b).toString("latin1").slice(0,60));
for(const f of ["gunzipSync","inflateSync","inflateRawSync","unzipSync"])for(const ff of [z.constants.Z_SYNC_FLUSH,z.constants.Z_NO_FLUSH,5])T("finishFlush "+ff+f,()=>z[f](({g,i:d})[f[0]==="g"||f[0]==="u"?"g":"i"].subarray(0,18),{finishFlush:ff}).toString());
const dic=Buffer.from("hello"),dd=z.deflateSync(D,{dictionary:dic}),dr=z.deflateRawSync(D,{dictionary:dic});
T("dict",()=>[z.inflateSync(dd,{dictionary:dic}),z.inflateRawSync(dr,{dictionary:dic})].map(String));
T("dict",()=>z.inflateSync(dd));T("dict",()=>z.inflateSync(dd,{dictionary:Buffer.from("x")}));T("dict",()=>z.inflateRawSync(dr));T("dictg",()=>z.gunzipSync(z.gzipSync(D,{dictionary:dic}),{dictionary:dic}).toString());
const big=z.gzipSync(Buffer.alloc(1e5));for(const m of [99999,1e5,1])T("max"+m,()=>z.gunzipSync(big,{maxOutputLength:m}).length);T("max",()=>z.gzipSync(D,{maxOutputLength:5}));
z.gunzip(big,{maxOutputLength:1000},(e,b)=>console.log("maxcb",e&&[e.name,e.code,e.message,Object.keys(e)],b));
for(const v of [undefined,1,[],new ArrayBuffer(2)])T("crc",()=>z.crc32(v));
for(const v of [undefined,"a",-1,2**32,1.5,0,5])T("crc init "+v,()=>z.crc32("hello",v));T("crc",()=>[z.crc32(""),z.crc32("é"),z.crc32(D,z.crc32(D)),z.crc32(new Uint16Array([1]))]);

const b = z.brotliCompressSync(D);
for(const o of [{params:{[c.BROTLI_PARAM_QUALITY]:4}},{params:{[c.BROTLI_PARAM_QUALITY]:44}},{params:{[c.BROTLI_PARAM_QUALITY]:"4"}},{params:{[c.BROTLI_PARAM_QUALITY]:-1}},{params:{[c.BROTLI_PARAM_QUALITY]:1.5}},{params:{[c.BROTLI_PARAM_LGWIN]:5}},{params:{[c.BROTLI_PARAM_LGWIN]:50}},{params:{99:1}},{params:{8:4}},{params:{9:1}},{params:{10:1}},{params:{7:1}},{params:{"-1":1}},{params:{a:1}},{params:5},{params:{1:true}},{params:{0:2,5:23}},{flush:5},{flush:3},{flush:-1},{finishFlush:9},{chunkSize:10},{maxOutputLength:3},{maxOutputLength:0},{info:true}])
 for(const f of ["brotliCompressSync","brotliDecompressSync"])T(f+" "+inspect(o),()=>{const r=z[f](f==="brotliDecompressSync"?b:D,o);return r.engine?[Object.keys(r),r.engine.bytesWritten]:f==="brotliDecompressSync"?r.length:z.brotliDecompressSync(r).toString()});
for(const [n,v] of Object.entries({empty:Buffer.alloc(0),cut:b.subarray(0,-1),cut5:b.subarray(0,5),bad:Buffer.from("garbage in here"),bad2:Buffer.from([0xff,0xff,0xff]),trail:Buffer.concat([b,Buffer.from("junk")]),two:Buffer.concat([b,b]),g:Buffer.concat([Buffer.from([31,139,8,0,0,0,0,0,0,3]),r])}))T(n,()=>z.brotliDecompressSync(v).toString());
for(const cl of ["Deflate","Gzip","Inflate","BrotliCompress","Unzip"]){T(cl,()=>{const s=new z[cl]();return [s._level,s._strategy,s._chunkSize,s.bytesWritten,s._closed,s.constructor.name]});T(cl+" call",()=>z[cl]() instanceof z[cl]);T(cl+" proto",()=>{const o=[];let p=z[cl].prototype;while(p&&p.constructor.name!=="Transform"){o.push([p.constructor.name,Object.getOwnPropertyNames(p).join()]);p=Object.getPrototypeOf(p)}return o.join(" | ")});}
T("len",()=>["Deflate","crc32","deflate","deflateSync","createDeflate","brotliCompress"].map(k=>[z[k].length,z[k].name]));
const log = (...a)=>console.log(...a);
async function S(n,f){log("--",n);try{await new Promise((ok,no)=>{f(ok);setTimeout(ok,20000).unref()})}catch(e){log("!",e.message)}}
const W=(s,tag="")=>{for(const e of ["data","end","finish","close","error","readable"].slice(0,5))s.on(e,(v)=>log(tag+e,e==="data"?v.length:e==="error"?[v.name,v.code,v.errno,v.message,Object.keys(v)].join():""));return s};
(async()=>{
await S("stream",(ok)=>{const s=W(z.createGzip());s.write(D,()=>log("written",s.bytesWritten));s.end("x",()=>log("ended"));s.on("close",ok)});
await S("error",(ok)=>{const s=W(z.createGunzip());s.write("garbage here",(e)=>log("written",e&&e.message));s.end();s.on("close",()=>{log(s.destroyed,s._closed);ok()})});
await S("cut",(ok)=>{const s=W(z.createGunzip());s.end(z.gzipSync(D).subarray(0,-1));s.on("close",ok)});
await S("trail",(ok)=>{const s=W(z.createGunzip());s.write(z.gzipSync(D));s.write("junkjunk");s.end();s.on("close",ok)});
await S("trail0",(ok)=>{const s=W(z.createGunzip());s.write(z.gzipSync(D));s.write(Buffer.alloc(4));s.write(z.gzipSync(D));s.end();s.on("close",ok)});
await S("dtrail",(ok)=>{const s=W(z.createInflate());s.write(z.deflateSync(D));s.write("junkjunk");s.end();s.on("close",ok)});
await S("flush",(ok)=>{const s=W(z.createDeflate());s.write(D);s.flush(()=>{log("flushed",s.bytesWritten);s.flush(c.Z_SYNC_FLUSH,()=>{log("again");s.end();})});s.on("close",ok)});
await S("flush none",(ok)=>{const s=W(z.createDeflate());s.write(D);s.flush(c.Z_NO_FLUSH,()=>{log("flushed");s.end()});s.on("close",ok)});
await S("flush after",(ok)=>{const s=W(z.createDeflate());s.end(D);s.on("end",()=>{s.flush(()=>log("flushed after end"));T("again",()=>s.reset());});setTimeout(()=>{T("flush closed",()=>s.flush(()=>log("cb")));ok()},100)});
await S("bad flush",(ok)=>{const s=z.createDeflate();T("bf",()=>s.flush(77,()=>log("cb")));s.on("error",e=>log("err",e.message));setTimeout(ok,50)});
await S("params",(ok)=>{const s=z.createDeflate({level:0}),o=[];s.on("data",d=>o.push(d));for(const a of [[],[10,0],[1,9],["a",1],[1]])T("params "+a,()=>s.params(...a));s.write(D);s.params(9,c.Z_DEFAULT_STRATEGY,(e)=>{log("params",e,s._level,s._strategy);s.end(D)});s.on("end",()=>{log(z.inflateSync(Buffer.concat(o)).toString());ok()})});
await S("params inflate",(ok)=>{const s=W(z.createInflate());T("p",()=>s.params(1,1,(e)=>{log("cb",e&&[e.code,e.message]);ok()}))});
await S("params brotli",(ok)=>{const s=W(z.createBrotliCompress());T("p",()=>s.params(1,1,(e)=>{log("cb",e);ok()}))});
await S("reset",(ok)=>{const s=z.createDeflate(),o=[];s.on("data",d=>o.push(d));s.write("aaaa");s.flush(()=>{o.length=0;s.reset();s.end(D)});s.on("end",()=>{log(z.inflateSync(Buffer.concat(o)).toString());ok()})});
await S("reset brotli",(ok)=>{const s=z.createBrotliCompress();T("r",()=>s.reset());ok()});
await S("close",(ok)=>{const s=W(z.createGzip());s.write(D);s.close(()=>{log("closed");s.close(()=>{log("closed 2");ok()})})});
await S("close in write",(ok)=>{const s=W(z.createGzip());s.write(Buffer.alloc(1e6),(e)=>log("w",e&&e.message));s.close();s.write("a",(e)=>log("w2",e&&e.message));setTimeout(ok,50)});
await S("destroy",(ok)=>{const s=W(z.createGzip());s.write(D);s.destroy(new Error("mine"));setTimeout(ok,50)});
await S("max stream",(ok)=>{const s=W(z.createGunzip({maxOutputLength:100}));s.end(z.gzipSync(Buffer.alloc(1e4)));s.on("close",ok)});
await S("info",(ok)=>{z.deflate(D,{info:true},(e,r)=>{log(e,Object.keys(r),r.engine.bytesWritten);ok()})});
await S("cb errors",(ok)=>{z.gunzip("abc",function(e,r){log(e.code,e.errno,e.message,r);ok()})});
await S("processChunk",(ok)=>{const s=z.createDeflate();T("pc",()=>z.inflateSync(s._processChunk(D,c.Z_FINISH)).toString());s._processChunk(D,c.Z_FINISH,(...a)=>log("pc cb",a));setTimeout(ok,50)});
await S("bytes",(ok)=>{const s=z.createInflate();s.resume();s.end(z.deflateSync(D));T("set",()=>{s.bytesWritten=5;return s.bytesWritten});s.on("end",()=>{log(s.bytesWritten,"bytesRead" in s,s.bytesRead);ok()})});
await S("chunks",(ok)=>{const s=z.createInflate({chunkSize:64}),o=[];s.on("data",d=>o.push(d.length));s.end(z.deflateSync(Buffer.alloc(200)));s.on("end",()=>{log(o.join());ok()})});
await S("string encodings",(ok)=>{const s=z.createDeflateRaw(),o=[];s.on("data",d=>o.push(d));s.write("6162","hex");s.end("YQ==","base64");s.on("end",()=>{log(z.inflateRawSync(Buffer.concat(o)).toString());ok()})});
await S("promisify",async(ok)=>{const p=promisify(z.gzip);log(z.gunzipSync(await p(D)).toString());await p(1).catch(e=>log(e.code));ok()});
await S("write type",(ok)=>{const s=z.createGzip();s.on("error",e=>log(e.message));T("w",()=>s.write(1));T("w",()=>s.write(null));ok()});
await S("brotli stream",(ok)=>{const s=z.createBrotliCompress(),o=[],r=W(z.createBrotliDecompress());s.on("data",d=>{o.push(d.length);r.write(d)});s.write(D);s.flush(()=>{log("flushed",o.length>0);s.end(D)});s.on("end",()=>{r.end()});r.on("close",ok)});
await S("brotli cut",(ok)=>{const r=W(z.createBrotliDecompress());r.end(b.subarray(0,-2));r.on("close",ok)});
await S("brotli bad",(ok)=>{const r=W(z.createBrotliDecompress());r.end("xxxxxxxxxxxxxxxxxxxxxx");r.on("close",ok)});
await S("brotli trail",(ok)=>{const r=W(z.createBrotliDecompress());r.write(b);r.end("junk");r.on("close",ok)});
await S("fixed",(ok)=>{for(const st of [0,1,2,3,4])log(z.inflateSync(z.deflateSync(D,{strategy:st})).toString());ok()});

// As `minizlib` does it: without waiting, and with a handle that outlives `_processChunk`.
await S("kept handle", (ok) => {
  for (const [make, open] of [["Gzip", "gunzipSync"], ["BrotliCompress", "brotliDecompressSync"]]) {
    const s = new z[make](), handle = s._handle, { close } = handle, parts = [];
    const [flush, finish] = make === "Gzip" ? [c.Z_FULL_FLUSH, c.Z_FINISH] : [c.BROTLI_OPERATION_FLUSH, c.BROTLI_OPERATION_FINISH];
    handle.close = () => {};
    for (const [data, kind] of [["one ", 0], ["two ", flush], ["three", finish]]) { parts.push(Buffer.from(s._processChunk(Buffer.from(data), kind))); s._handle = handle; }
    handle.close = close;
    s.close();
    log(z[open](Buffer.concat(parts)).toString(), parts[1].length > 0, s._closed);
  }
  ok();
});
// All at once, with more output than one step gives.
await S("many", (ok) => { let left = 0; for (const [pack, unpack] of pairs) for (const [name, data] of Object.entries(datas)) { left++; z[pack](data, pack === "brotliCompress" ? { params: { [c.BROTLI_PARAM_QUALITY]: 3 } } : {}, (e, packed) => z[unpack](packed, (e, out) => { if (e || !out.equals(data)) log(unpack, name, e); if (--left === 0) ok(log("all")); })); } });
for (const [pack, unpack] of pairs) await S(unpack, (ok) => { const parts = [], s = z["create" + pack[0].toUpperCase() + pack.slice(1)](pack === "brotliCompress" ? { params: { [c.BROTLI_PARAM_QUALITY]: 2 } } : {}); s.pipe(z["create" + unpack[0].toUpperCase() + unpack.slice(1)]()).on("data", (d) => parts.push(d)).on("end", () => { log(Buffer.concat(parts).equals(datas.words)); ok(); }); for (let at = 0; at < datas.words.length; at += 70001) s.write(datas.words.subarray(at, at + 70001)); s.end(); });
})();
// The older way to the constants.
log("old names", ["Z_SYNC_FLUSH", "Z_DEFAULT_WINDOWBITS", "BROTLI_PARAM_QUALITY"].map((name) => z[name]), Object.keys(z).includes("Z_SYNC_FLUSH"));
