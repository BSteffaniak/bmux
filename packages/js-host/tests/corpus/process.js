// process, as far as it does not depend on the machine.
console.log(process.argv.length, process.argv[1].endsWith('process.js'), process.argv.slice(2));
console.log(typeof process.env.PATH, process.env.NOT_SET_ANYWHERE, 'PATH' in process.env, typeof process.pid);
console.log(process.cwd() === process.cwd(), typeof process.platform, typeof process.arch, process.exitCode);
process.stdout.write('no line feed;');
process.stdout.write(new Uint8Array([32, 98, 121, 116, 101, 115, 10]));
try { process.stdout.write(5); } catch (e) { console.log(e.name); }
try { process.exit('x'); } catch (e) { console.log(e.name); }
console.log(Object.prototype.toString.call(process));
process.exitCode = 3;
setTimeout(() => { console.log('last words'); process.exit(); console.log('never'); }, 1);
setTimeout(() => console.log('never'), 50);
