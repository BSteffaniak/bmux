//! What restricted programs may do with files and links. Every link here leads to another place
//! in the test's own directory.
#![allow(clippy::disallowed_methods)] // The files of tests.
#![cfg(unix)]

mod support;

use std::os::unix::fs::symlink;
use std::path::PathBuf;

use bmux_js_host::{Access, Permissions, Place};
use support::run_restricted;

/// Prints `ok`, or the code of the error and what it needs.
const TRY: &str = "const fs = require('fs'); const { constants: C } = fs; const out = '../out/';
    const t = (name, act) => { let r = 'ok'; try { act(); }
        catch (e) { r = `${e.code}${e.permission ? ' ' + e.permission.slice(10) : ''}`; }
        console.log(name, r); };\n";

/// A project `p` with links out of it, and a place `out` beside it with a link in.
struct Tree(PathBuf);

impl Tree {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-fs-access-{name}-{}", std::process::id());
        let root = bmux_test_tmp::root().join(name);
        for directory in ["p/dir", "out/dir"] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        let tree = Self(root.canonicalize().unwrap());
        for (file, text) in [
            ("p/file", "mine"),
            ("p/dir/inner", "inner"),
            ("out/file", "theirs"),
            ("out/dir/inner", "their inner"),
        ] {
            std::fs::write(tree.0.join(file), text).unwrap();
        }
        for (target, link) in [
            ("../out/file", "p/to-file"),
            ("../out/dir", "p/to-dir"),
            ("../out/new", "p/to-new"),
            ("../../out/dir", "p/dir/to-dir"),
            ("../p/file", "out/to-mine"),
        ] {
            symlink(target, tree.0.join(link)).unwrap();
        }
        tree
    }

    /// What `code` prints. Nothing outside the project may change.
    fn run(&self, code: &str, access: Access) -> String {
        let main = self.0.join("p/main.js");
        std::fs::write(&main, format!("{TRY}{code}")).unwrap();
        let run = run_restricted(&main, access);
        assert_eq!(run.err, "");
        let text = |name: &str| std::fs::read_to_string(self.0.join(name)).unwrap();
        assert_eq!(text("out/file"), "theirs");
        assert_eq!(text("out/dir/inner"), "their inner");
        assert!(self.0.join("out/to-mine").is_symlink());
        let mut names: Vec<_> = std::fs::read_dir(self.0.join("out"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["dir", "file", "to-mine"]);
        run.out
    }

    /// [`Self::run`], where it may read `read` and write `write`.
    fn tries(&self, code: &str, read: &[&str], write: &[&str]) -> String {
        let places = |names: &[&str]| {
            let place = |name: &&str| Place::Under(self.0.join(name));
            names.iter().map(place).collect()
        };
        let permissions = Permissions {
            read: places(read),
            write: places(write),
            ..Permissions::default()
        };
        self.run(code, Access::Restricted(permissions))
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn links_are_not_followed_out() {
    let tree = Tree::new("through");
    let code = "
        for (const name of ['to-file', 'to-dir/inner', out + 'file']) {
            t('read', () => fs.readFileSync(name)); t('stat', () => fs.statSync(name));
            t('write', () => fs.writeFileSync(name, 'x')); t('append', () => fs.appendFileSync(name, 'x'));
            t('truncate', () => fs.truncateSync(name)); t('chmod', () => fs.chmodSync(name, 0o600));
            t('utimes', () => fs.utimesSync(name, 1, 1)); t('chown', () => fs.chownSync(name, -1, -1));
            t('copy from', () => fs.copyFileSync(name, 'copy')); t('copy to', () => fs.copyFileSync('file', name));
            t('exists', () => fs.existsSync(name)); t('realpath', () => fs.realpathSync(name));
        }
        t('new', () => fs.writeFileSync('to-new', 'x')); t('list', () => fs.readdirSync('to-dir'));
        t('in', () => fs.writeFileSync('to-dir/x', 'x')); t('mkdir', () => fs.mkdirSync('to-dir/x'));
        t('mkdir -p', () => fs.mkdirSync('to-dir/x/y', { recursive: true }));
        t('mkdtemp', () => fs.mkdtempSync('to-dir/x')); t('unlink', () => fs.unlinkSync('to-dir/inner'));
        t('rm', () => fs.rmSync('to-dir/inner')); t('rename', () => fs.renameSync('to-dir/inner', 'x'));
        t('rename to', () => fs.renameSync('file', 'to-dir/x')); t('link', () => fs.linkSync('file', 'to-dir/x'));
        t('symlink', () => fs.symlinkSync('file', 'to-dir/x')); t('unlink theirs', () => fs.unlinkSync(out + 'to-mine'));
        t('rename theirs', () => fs.renameSync(out + 'to-mine', 'x')); t('lstat', () => fs.lstatSync(out + 'to-mine'));";
    let refused = tree.tries(code, &["p"], &["p"]);
    for line in refused.lines() {
        assert!(line.contains(" ERR_ACCESS_DENIED "), "{line}");
    }
    assert_eq!(refused.lines().count(), 3 * 12 + 15);
}

#[test]
fn streams_are_not_led_out() {
    let tree = Tree::new("streams");
    let code = "
        const s = (name, stream) => new Promise((done) => {
            let r = 'ok';
            stream.on('error', (e) => { r = `${e.code} ${e.permission}`; }).on('close', () => { console.log(name, r); done(); });
            if (stream.write) stream.end('mine'); else stream.resume();
        });
        (async () => {
            for (const name of ['to-file', 'to-dir/inner', out + 'file']) {
                await s('read', fs.createReadStream(name)); await s('write', fs.createWriteStream(name));
                await s('append', fs.createWriteStream(name, { flags: 'a' }));
            }
            await s('new', fs.createWriteStream('to-new'));
            await s('mine', fs.createWriteStream('file')); await s('mine', fs.createReadStream('file'));
        })();";
    let result = tree.tries(code, &["p"], &["p"]);
    let refused = result.lines().take_while(|line| *line != "mine ok");
    let refused: Vec<_> = refused.collect();
    assert_eq!(refused.len(), 10, "{result}");
    for line in refused {
        assert!(line.contains(" ERR_ACCESS_DENIED FileSystem"), "{line}");
    }
    assert!(result.ends_with("mine ok\nmine ok\n"), "{result}");
}

#[test]
fn trees_are_not_walked_out() {
    let tree = Tree::new("trees");
    let code = "
        t('cp file', () => fs.cpSync('to-file', 'n', { dereference: true })); t('cp into', () => fs.cpSync('file', 'to-dir/n'));
        t('cp tree in', () => fs.cpSync('to-dir', 'n', { recursive: true, dereference: true }));
        t('cp tree', () => fs.cpSync(out, 'n', { recursive: true }));
        t('cp out', () => fs.cpSync('dir', out + 'n', { recursive: true }));
        t('cp below', () => fs.cpSync('dir', 'n', { recursive: true, dereference: true }));
        t('glob', () => fs.globSync('to-dir/*')); t('glob', () => fs.globSync('../out/*'));
        t('glob', () => fs.globSync('*', { cwd: 'to-dir' }));
        t('glob', () => fs.globSync('**/inner', { followSymlinks: true }));
        t('opendir', () => fs.opendirSync('to-dir'));
        t('watch', () => fs.watch('to-file')); t('watch', () => fs.watch('to-dir', { recursive: true }));
        t('watchFile', () => fs.watchFile('to-file', () => {}));
        t('for a while', () => fs.mkdtempDisposableSync('to-dir/x'));
        fs.promises.cp('to-file', 'n', { dereference: true }).catch((e) => t('cp', () => { throw e; }));";
    let refused = tree.tries(code, &["p"], &["p"]);
    for line in refused.lines() {
        assert!(line.contains(" ERR_ACCESS_DENIED "), "{line}");
    }
    assert_eq!(refused.lines().count(), 16, "{refused}");
    // The links themselves can be copied, as they can be made.
    let code = "
        fs.rmSync('n', { recursive: true, force: true });
        t('cp', () => fs.cpSync('dir', 'n', { recursive: true })); t('copied', () => fs.readdirSync('n/to-dir'));
        console.log(fs.globSync('**').sort().join(' ')); console.log(fs.globSync(['to-*', '**/to-dir', '*/']).sort().join(' '));
        const all = fs.opendirSync('dir', { recursive: true }), names = [];
        for (let e; (e = all.readSync());) names.push(e.name);
        console.log(names.sort().join(' '));
        const heard = []; const w = fs.watch('.', { recursive: true }, (type, name) => heard.push(name));
        fs.writeFileSync('dir/new', ''); fs.promises.watch(out).next().catch((e) => console.log(e.code));
        setTimeout(() => { w.close(); console.log(heard.includes('dir/new')); }, 200);";
    let own = tree.tries(code, &["p"], &["p"]);
    assert_eq!(
        own,
        "cp ok\ncopied ERR_ACCESS_DENIED Read\n\
         . dir dir/inner dir/to-dir file main.js n n/inner n/to-dir to-dir to-file to-new\n\
         dir dir/to-dir n n/to-dir to-dir to-file to-new\ninner to-dir\nERR_ACCESS_DENIED\ntrue\n"
    );
}

#[test]
fn links_in_an_open_place_can_be_handled_themselves() {
    let tree = Tree::new("itself");
    let code = "
        t('lstat', () => fs.lstatSync('to-file')); t('readlink', () => fs.readlinkSync('to-dir'));
        t('lutimes', () => fs.lutimesSync('to-file', 1, 1)); t('lchown', () => fs.lchownSync('to-file', -1, -1));
        t('rename', () => fs.renameSync('to-file', 'moved')); t('moved', () => fs.readFileSync('moved'));
        t('exclusive', () => fs.writeFileSync('to-new', 'x', { flag: 'wx' }));
        t('exclusive copy', () => fs.copyFileSync('file', 'to-new', C.COPYFILE_EXCL));
        t('no follow', () => fs.openSync('to-dir', C.O_RDONLY | C.O_NOFOLLOW));
        console.log(fs.readdirSync('.', { recursive: true }).join());
        t('unlink', () => fs.unlinkSync('to-new')); t('slash', () => fs.rmSync('dir/to-dir/', { recursive: true }));
        t('rm', () => fs.rmSync('to-dir', { recursive: true })); t('tree', () => fs.rmSync('dir', { recursive: true }));
        t('from theirs', () => fs.readFileSync('file'));
        t('make', () => fs.symlinkSync('../out/file', 'made')); t('use', () => fs.readFileSync('made'));
        console.log(fs.readdirSync('.').join());";
    assert_eq!(
        tree.tries(code, &["p"], &["p"]),
        "lstat ok\nreadlink ok\nlutimes ok\nlchown ok\nrename ok\n\
         moved ERR_ACCESS_DENIED Read\nexclusive EEXIST\nexclusive copy EEXIST\nno follow ELOOP\n\
         dir,file,main.js,moved,to-dir,to-new,dir/inner,dir/to-dir\n\
         unlink ok\nslash ERR_ACCESS_DENIED Read\nrm ok\ntree ok\nfrom theirs ok\n\
         make ok\nuse ERR_ACCESS_DENIED Read\nfile,made,main.js,moved\n"
    );
}

#[test]
fn reading_and_writing_are_two_permissions() {
    let tree = Tree::new("two");
    let code = "
        const open = (flags) => () => fs.closeSync(fs.openSync('file', flags));
        t('r', open('r')); t('r+', open('r+')); t('w', open('w')); t('a', open('a'));
        t('cut', open(C.O_RDONLY | C.O_TRUNC)); t('create', open(C.O_RDONLY | C.O_CREAT)); t('odd', open(3));
        const fd = fs.openSync('file', 'r');
        t('fstat', () => fs.fstatSync(fd)); t('fchmod', () => fs.fchmodSync(fd, 0o600));
        t('fchown', () => fs.fchownSync(fd, -1, -1)); t('futimes', () => fs.futimesSync(fd, 1, 1));
        t('rename', () => fs.renameSync('file', 'x')); t('link', () => fs.linkSync('file', 'x'));
        t('rm', () => fs.rmSync('file'));";
    let denied = |need: &str, names: &[&str]| -> String {
        let line = |name: &&str| format!("{name} ERR_ACCESS_DENIED {need}\n");
        names.iter().map(line).collect()
    };
    assert_eq!(
        tree.tries(code, &["p"], &[]),
        [
            "r ok\n".to_string(),
            denied("Write", &["r+", "w", "a", "cut", "create", "odd"]),
            "fstat ok\n".to_string(),
            denied(
                "Write",
                &["fchmod", "fchown", "futimes", "rename", "link", "rm"]
            ),
        ]
        .concat()
    );
    // A second name would open a file for writing, a new one for reading.
    let code = "
        t('link', () => fs.linkSync(out + 'file', 'x')); t('read', () => fs.readFileSync(out + 'file'));
        t('copy', () => fs.copyFileSync(out + 'file', 'x')); t('own', () => fs.linkSync('file', 'y'));";
    assert_eq!(
        tree.tries(code, &["p", "out"], &["p"]),
        "link ERR_ACCESS_DENIED Write\nread ok\ncopy ok\nown ok\n"
    );
    let code = "
        t('write', () => fs.writeFileSync('new', 'x')); t('read', () => fs.readFileSync('new'));
        t('rename', () => fs.renameSync('new', 'newer')); t('link', () => fs.linkSync('new', 'newer'));
        t('unlink', () => fs.unlinkSync('new')); t('list', () => fs.readdirSync('.'));";
    assert_eq!(
        tree.tries(code, &[], &["p"]),
        "write ok\nread ERR_ACCESS_DENIED Read\nrename ERR_ACCESS_DENIED Read\n\
         link ERR_ACCESS_DENIED Read\nunlink ok\nlist ERR_ACCESS_DENIED Read\n"
    );
}

/// Who opens a link opens what it leads to, and the link.
#[test]
fn a_link_can_be_the_place_that_is_open() {
    let tree = Tree::new("place");
    let code = "
        t('through', () => fs.readFileSync('to-dir/inner')); t('itself', () => fs.readlinkSync('to-dir'));
        t('beside', () => fs.readlinkSync('to-file')); t('target', () => fs.readFileSync(out + 'dir/inner'));
        t('more', () => fs.readFileSync(out + 'file'));";
    assert_eq!(
        tree.tries(code, &["p/to-dir"], &[]),
        "through ok\nitself ok\nbeside ERR_ACCESS_DENIED Read\ntarget ok\n\
         more ERR_ACCESS_DENIED Read\n"
    );
}

/// Where nothing is restricted: links go, what they lead to stays ([`Tree::run`] looks).
#[test]
fn removing_a_tree_leaves_what_links_lead_to() {
    let tree = Tree::new("remove");
    let code = "fs.rmSync('dir', { recursive: true }); fs.rmSync('to-dir', { recursive: true, force: true });
        console.log(fs.readdirSync('.').join());";
    assert_eq!(
        tree.run(code, Access::Open),
        "file,main.js,to-file,to-new\n"
    );
}

/// The forms with callbacks and promises say the same, never by throwing.
#[test]
fn later_forms_need_the_same() {
    let tree = Tree::new("later");
    let out = tree.tries(
        "const say = (name) => (e) => console.log(name, e ? `${e.code} ${e.permission?.slice(10)}` : 'ok');
         const p = fs.promises;
         (async () => {
             for (const [name, ...args] of [['stat', out + 'file'], ['readFile', 'to-file'], ['lstat', 'to-file'], ['writeFile', 'to-new', 'x'],
                 ['unlink', out + 'to-mine'], ['rm', out + 'dir', { recursive: true }], ['copyFile', 'to-file', 'copy'], ['link', out + 'file', 'hard'],
                 ['symlink', out + 'file', 'soft'], ['readFile', 'soft'], ['mkdir', 'to-dir/new'], ['truncate', 'to-file'], ['chmod', 'to-file', 0o600]]) {
                 await new Promise((next) => fs[name](...args, (e) => { say(name)(e); next(); }));
                 await p[name](...args).then(() => say(name)(), say(name));
             }
             fs.exists(out + 'file', (is) => console.log(is));
         })();",
        &["p"],
        &["p"],
    );
    assert_eq!(
        out,
        "stat ERR_ACCESS_DENIED Read\nstat ERR_ACCESS_DENIED Read\n\
         readFile ERR_ACCESS_DENIED Read\nreadFile ERR_ACCESS_DENIED Read\n\
         lstat ok\nlstat ok\n\
         writeFile ERR_ACCESS_DENIED Write\nwriteFile ERR_ACCESS_DENIED Write\n\
         unlink ERR_ACCESS_DENIED Write\nunlink ERR_ACCESS_DENIED Write\n\
         rm ERR_ACCESS_DENIED Read\nrm ERR_ACCESS_DENIED Read\n\
         copyFile ERR_ACCESS_DENIED Read\ncopyFile ERR_ACCESS_DENIED Read\n\
         link ERR_ACCESS_DENIED Read\nlink ERR_ACCESS_DENIED Read\n\
         symlink ok\nsymlink EEXIST undefined\n\
         readFile ERR_ACCESS_DENIED Read\nreadFile ERR_ACCESS_DENIED Read\n\
         mkdir ERR_ACCESS_DENIED Write\nmkdir ERR_ACCESS_DENIED Write\n\
         truncate ERR_ACCESS_DENIED Read\ntruncate ERR_ACCESS_DENIED Read\n\
         chmod ERR_ACCESS_DENIED Write\nchmod ERR_ACCESS_DENIED Write\nfalse\n"
    );
}

/// A script cannot change what a path leads to between the check and the act.
#[test]
fn links_made_after_the_check_change_nothing() {
    let tree = Tree::new("swap");
    let out = tree.tries(
        "let done = 0, seen = new Set();
         const next = () => { if (++done === 200) console.log([...seen].sort().join()); };
         for (let i = 0; i < 100; i++) {
             fs.mkdirSync('d'); fs.writeFileSync('d/file', 'mine');
             fs.readFile('d/file', 'utf8', (e, text) => { seen.add(e?.code ?? text); next(); });
             fs.writeFile('d/file', 'mine', (e) => { seen.add(e?.code ?? 'written'); next(); });
             fs.renameSync('d', 'old'); fs.symlinkSync('../out', 'd');
             fs.unlinkSync('d'); fs.rmSync('old', { recursive: true });
         }",
        &["p"],
        &["p"],
    );
    assert!(!out.contains("theirs"), "{out}");
    assert!(out.contains("written"), "{out}");
}
