// `module.SourceMap` by itself.
const { SourceMap } = require("module");
const tell = (run) => { try { console.log(JSON.stringify(run())); } catch ({ name, code, message }) { console.log(name, code, message); } };
const payload = { version: 3, sources: ["a.ts", "b.ts"], names: ["x", "y"], sourceRoot: "root", mappings: "EAAA,GCGI,I;;ADIJC", sourcesContent: ["x", null] };
const map = new SourceMap(payload, { lineLengths: [9, 8] });
for (const [line, column] of [[0, 0], [0, 2], [0, 4], [0, 5], [0, 9], [1, 0], [2, 0], [9, 9], [-1, 0], ["a", 1], []]) tell(() => [line, column, map.findEntry(line, column)]);
for (const [line, column] of [[1, 1], [1, 3], [1, 7], [1, 10], [3, 1], [9, 9]]) tell(() => [line, column, map.findOrigin(line, column)]);
tell(() => [map.payload, map.payload === payload, map.payload === map.payload, map.lineLengths]);
tell(() => [new SourceMap(payload).lineLengths === undefined, Object.keys(map), SourceMap.length, Object.getOwnPropertyNames(SourceMap.prototype)]);
tell(() => new SourceMap());
tell(() => new SourceMap(1));
const part = (line, column, source, mappings) => ({ offset: { line, column }, map: { version: 3, sources: [source], names: ["q"], mappings } });
const parts = new SourceMap({ version: 3, sections: [part(1, 3, "s.ts", "AAAAA;CACA,CAAAA"), part(5, 0, "r.ts", "CAEE,CAAAA")] });
for (const [line, column] of [[1, 2], [1, 4], [2, 1], [5, 1], [6, 0]]) tell(() => parts.findEntry(line, column));
