//! What becomes of each piece of TypeScript.
//!
//! In these tables `~` stands for a blank, so that every column can be seen to stay.

use bmux_ts::{Options, to_javascript};

fn javascript(source: &str) -> String {
    match to_javascript(source, &Options::default()) {
        Ok(result) => result.code,
        Err(error) => panic!("{source}\n{error}"),
    }
}

/// Checks that the source becomes `expected`, and that the engine can read that.
fn check(source: &str, expected: &str) {
    let code = javascript(source);
    let expected = expected.replace('~', " ");
    assert_eq!(code, expected, "from:\n{source}");
    assert_eq!(
        code.encode_utf16().count(),
        source.encode_utf16().count(),
        "columns moved in:\n{source}"
    );
    parse(&code);
}

fn parse(code: &str) {
    let mut error = None;
    for module in [true, false] {
        let arena = bmux_js::arena::Arena::default();
        let options = bmux_js::parser::ParseOptions {
            module,
            ..Default::default()
        };
        match bmux_js::parser::parse(code, &arena, options) {
            Ok(_) => return,
            Err(found) => error = Some(found),
        }
    }
    panic!("the engine cannot read:\n{code}\n{error:?}");
}

fn check_all(table: &[(&str, &str)]) {
    for (source, expected) in table {
        check(source, expected);
    }
}

#[test]
fn annotations_are_blanked() {
    check_all(&[
        ("let a: T = 1;", "let a~~~ = 1;"),
        ("let a!: T, b;", "let a~~~~, b;"),
        ("const {a, b: [c]}: T = d;", "const {a, b: [c]}~~~ = d;"),
        ("let a: A<B<C>>= 1;", "let a~~~~~~~~~= 1;"),
        ("let f: (a: A) => B = c;", "let f~~~~~~~~~~~~~ = c;"),
        (
            "let a: typeof b.c<D>['e'][];",
            "let a~~~~~~~~~~~~~~~~~~~~~~;",
        ),
        (
            "function f<T>(a: T, b?: T, c?, ...d: T[]): T {}",
            "function f~~~(a~~~, b~~~~, c~, ...d~~~~~)~~~ {}",
        ),
        ("function f(this: T, a) {}", "function f(~~~~~~~~~a) {}"),
        ("function f(this: T) {}", "function f(~~~~~~~) {}"),
        ("function f(a = <T>b) {}", "function f(a = ~~~b) {}"),
        ("function f(a): a is T {}", "function f(a)~~~~~~~~ {}"),
        ("function f(a): asserts a {}", "function f(a)~~~~~~~~~~~ {}"),
        (
            "function f(a): asserts a is T {}",
            "function f(a)~~~~~~~~~~~~~~~~ {}",
        ),
        (
            "for (const a: T of b as T[]) {}",
            "for (const a~~~ of b~~~~~~~) {}",
        ),
        (
            "for (let i: T = 0; i < 1;) {}",
            "for (let i~~~ = 0; i < 1;) {}",
        ),
        (
            "try {} catch (e: unknown) {}",
            "try {} catch (e~~~~~~~~~) {}",
        ),
        (
            "({ a(b: T): T {}, get c(): T { return 1 } })",
            "({ a(b~~~)~~~ {}, get c()~~~ { return 1 } })",
        ),
        (
            "({ async *a<T>(b: T) {}, [c as T]: d! })",
            "({ async *a~~~(b~~~) {}, [c~~~~~]: d~ })",
        ),
    ]);
}

#[test]
fn declarations_of_types_are_blanked() {
    for source in [
        "interface A { b: C }",
        "interface A<T = {}> extends B<T>, C.D { (a): b; new (a): b; readonly [c: d]: e; f?(): g }",
        "export interface A {}",
        "export default interface A {}",
        "type A = 1;",
        "type A<T extends B = C> = T | { [K in keyof T as `a${K}`]-?: T[K] };",
        "type A = | 'a' | -1 | [a: B, c?: D, ...e: F[]] | readonly G[] | unique symbol;",
        "type A = B extends (infer C extends D)[] ? C : B extends E ? 1 : 2;",
        "type A = B extends infer C extends D ? 1 : 2;",
        "type A = (<T>() => T extends B ? 1 : 2) extends <T>() => T extends C ? 1 : 2 ? 3 : 4;",
        "type A = new (a: B) => C;",
        "type A = abstract new () => typeof import('b', { with: { c: 'd' } }).e<F>;",
        "type A = ({ a, b: [c] }: B, [d]: C) => asserts d is E;",
        "type A = { get a(): B; set a(c: B); get: 1; set?: 2; readonly: 3; new: 4 };",
        "type A = { a: B\n c(): D\n }",
        "type A = `a${B}c${`d${E}`}`;",
        "type A = (((a: B) => C) | D)[];",
        "export type A = 1;",
        "declare const a: B, c: D;",
        "declare let a;",
        "declare function a(b: C): D;",
        "declare class A { b: C; constructor(d); e(): F }",
        "declare enum A { B = c() , D }",
        "declare const enum A { B }",
        "declare namespace A.B { const c; function d(); export { c } }",
        "declare module 'a' { export default b; import c from 'd'; export = e }",
        "declare module 'a';",
        "declare global { interface A {} var b: C }",
        "declare type A = 1;",
        "declare abstract class A {}",
        "export declare const a: B;",
        "namespace A { export type B = 1; interface C {} namespace D {} }",
        "function a(b: C): D;",
        "import type A from 'b';",
        "import type { A } from 'b';",
        "import type * as A from 'b';",
        "import type from from 'b';",
        "import type A = require('b');",
        "import { type A } from 'b';",
        "export type { A } from 'b';",
        "export type { A };",
        "export type * from 'b';",
        "export type * as A from 'b';",
        "export { type A } from 'b';",
        "export as namespace A;",
    ] {
        let code = javascript(source);
        assert!(code.trim().is_empty(), "{source}\nleft {code}");
        assert_eq!(code.lines().count(), source.lines().count(), "{source}");
    }
}

#[test]
fn words_of_typescript_are_also_names() {
    for source in [
        "type = 1; type\nA = 2;",
        "var type, declare, namespace, module, abstract, as, is, asserts;",
        "declare\nlet a;",
        "abstract\nclass A {}",
        "namespace\nA\n{}",
        "interface\nA\n{}",
        "a = { type, declare: 1, readonly() {}, as, async, get, set, static: 1 };",
        "class A { readonly; declare = 1; private() {} abstract\n b; static; get; set; async }",
        "as(satisfies); type(1); global.a; declare.b; module.exports = 1;",
        "import { type } from 'a'; type;",
        "import { type as a } from 'b'; a;",
        "import type from 'a'; type;",
        "import type, { a } from 'b'; type(a);",
        "let async; async\nfunction f() {}",
        "for (async of => 1; 0;) {}",
        "let of = 1; for (of of of) {}",
        "enumerate = 1;",
    ] {
        check(source, source);
    }
    check(
        "import { type as as, type as, type as as b } from 'a'; as;",
        "import { type as as, ~~~~~~~~ ~~~~~~~~~~~~ } from 'a'; as;",
    );
}

#[test]
fn operators_on_types_are_blanked() {
    check_all(&[
        ("a as T;", "a~~~~~;"),
        ("a as const;", "a~~~~~~~~~;"),
        ("a satisfies T as U;", "a~~~~~~~~~~~~~~~~~;"),
        ("a!.b![c]!(d)!;", "a~.b~[c]~(d)~;"),
        ("a! = b! == c! ? d! : e!;", "a~ = b~ == c~ ? d~ : e~;"),
        ("a !== b; a != b;", "a !== b; a != b;"),
        ("<T>a; <T><U>a;", "~~~a; ~~~~~~a;"),
        ("(a as T) = 1; (<T>a).b = 1;", "(a~~~~~) = 1; (~~~a).b = 1;"),
        ("a as T ? b : c;", "a~~~~~ ? b : c;"),
        ("a as T | U || b;", "a~~~~~~~~~ || b;"),
        ("a as number < b;", "a~~~~~~~~~~ < b;"),
        (
            "[...a as T]; ({ ...a as T });",
            "[...a~~~~~]; ({ ...a~~~~~ });",
        ),
        ("a as (b: C) => D;", "a~~~~~~~~~~~~~~~;"),
        ("if (a! < b!) c!++;", "if (a~ < b~) c~++;"),
        ("`${a as T}${<T>b}`;", "`${a~~~~~}${~~~b}`;"),
    ]);
}

#[test]
fn as_binds_like_a_comparison() {
    // What follows takes all that `as` did.
    for (source, expected) in [
        ("a + b as T * c", "(a + b )~~~~ * c"),
        ("a + b as T as U * c", "(a + b~~~~~ )~~~~ * c"),
        ("a == b + c as T * d", "a == (b + c )~~~~ * d"),
        ("x = a as T + b", "x = (a )~~~~ + b"),
        ("a + b as T < c", "a + b~~~~~ < c"),
    ] {
        if source.contains("T < c") {
            assert!(to_javascript(source, &Options::default()).is_err());
            continue;
        }
        assert_eq!(javascript(source), expected.replace('~', " "), "{source}");
    }
}

#[test]
fn angle_brackets_are_types_or_comparisons() {
    check_all(&[
        ("f<T>(a);", "f~~~(a);"),
        ("f<T, U<V>>(a);", "f~~~~~~~~~(a);"),
        ("f<T>`a`;", "f~~~`a`;"),
        ("new A<T>(b); new A<T>;", "new A~~~(b); new A~~~;"),
        ("a?.b?.<T>(c);", "a?.b?.~~~(c);"),
        ("f<<T>(a: T) => U>(b);", "f~~~~~~~~~~~~~~~~(b);"),
        ("let a = b<T>;", "let a = b~~~;"),
        ("let a = b<T>\nc;", "let a = b~~~\nc;"),
        ("a(b<c, d>(e));", "a(b~~~~~~(e));"),
        ("a = b<c>[d];", "a = b<c>[d];"),
        // As in JavaScript.
        ("a < b > c;", "a < b > c;"),
        ("a<b>>c;", "a<b>>c;"),
        ("a<b>=c;", "a<b>=c;"),
        ("a<b>-c;", "a<b>-c;"),
        ("a(b<c, d>e);", "a(b<c, d>e);"),
        ("a < b || c > (d);", "a < b || c > (d);"),
        ("a < 1 && b > (2);", "a < 1 && b > (2);"),
        ("i<j&&k>(l);", "i<j&&k>(l);"),
        (
            "a << b; a <<= b; a >>>= b >>> c;",
            "a << b; a <<= b; a >>>= b >>> c;",
        ),
        ("while (a < b) c > d;", "while (a < b) c > d;"),
    ]);
}

#[test]
fn arrow_functions_are_told_from_conditions() {
    check_all(&[
        ("(a: T): U => b;", "(a~~~)~~~ => b;"),
        ("(a?, b?: T) => c;", "(a~, b~~~~) => c;"),
        ("(this: T, a) => b;", "(~~~~~~~~~a) => b;"),
        (
            "({ a = 1 }: T = {}, [b]: U) => a;",
            "({ a = 1 }~~~ = {}, [b]~~~) => a;",
        ),
        ("(...a: T[]) => a;", "(...a~~~~~) => a;"),
        ("(): T => a;", "()~~~ => a;"),
        ("(a): a is T => a;", "(a)~~~~~~~~ => a;"),
        ("(a): (() => T) => a;", "(a)~~~~~~~~~~~ => a;"),
        ("(a): { b: T } => a;", "(a)~~~~~~~~~~ => a;"),
        (
            "async (a: T): Promise<T> => a;",
            "async (a~~~)~~~~~~~~~~~~ => a;",
        ),
        ("async a => await a;", "async a => await a;"),
        ("async(a); async (a);", "async(a); async (a);"),
        ("<T>(a: T) => a;", "~~~(a~~~) => a;"),
        (
            "<const T, U extends V = W>(a) => a;",
            "~~~~~~~~~~~~~~~~~~~~~~~~~~(a) => a;",
        ),
        ("<T,>(a) => a;", "~~~~(a) => a;"),
        ("async <T>(a: T) => a;", "async ~~~(a~~~) => a;"),
        ("<T>(a).b;", "~~~(a).b;"),
        // `a ? b : c`
        ("a ? (b) : c;", "a ? (b) : c;"),
        ("a ? (b) : c => d;", "a ? (b) : c => d;"),
        ("a ? (b): c => d : e;", "a ? (b)~~~ => d : e;"),
        ("a ? (b: T): c => d : e;", "a ? (b~~~)~~~ => d : e;"),
        ("a ? (): c => d : e;", "a ? ()~~~ => d : e;"),
        ("a ? (b, c) : (d) => e;", "a ? (b, c) : (d) => e;"),
        ("a ? (b) : (c): T => d;", "a ? (b) : (c)~~~ => d;"),
        ("a ? b ? (c) : d : e;", "a ? b ? (c) : d : e;"),
        ("a ? (b) : c ? (d) : e => f;", "a ? (b) : c ? (d) : e => f;"),
        ("a ? { b: (c): T => d } : e;", "a ? { b: (c)~~~ => d } : e;"),
        ("a ? (b, (c): T => d) : e;", "a ? (b, (c)~~~ => d) : e;"),
        ("a ? async (b): T => c : d;", "a ? async (b)~~~ => c : d;"),
        ("a ?.5 : 1; a?.b;", "a ?.5 : 1; a?.b;"),
        (
            "switch (a) { case (b): c => d; }",
            "switch (a) { case (b): c => d; }",
        ),
        (
            "switch (a) { case (b) as T: c; }",
            "switch (a) { case (b)~~~~~: c; }",
        ),
    ]);
}

#[test]
fn slashes_are_divisions_or_regular_expressions() {
    check_all(&[
        ("a / b / c;", "a / b / c;"),
        (
            "a = /b<c>/g; let d: T = /[/\"]/;",
            "a = /b<c>/g; let d~~~ = /[/\"]/;",
        ),
        ("if (a) /b: c/.d();", "if (a) /b: c/.d();"),
        ("a! / b! / c;", "a~ / b~ / c;"),
        ("a++ / b; ({}) / c;", "a++ / b; ({}) / c;"),
        ("{} /a: b/.c;", "{} /a: b/.c;"),
        ("`${a}` / b;", "`${a}` / b;"),
        ("a /= b;", "a /= b;"),
        ("() => /`/;", "() => /`/;"),
        ("/=a: b/.c;", "/=a: b/.c;"),
    ]);
}

#[test]
fn blanks_do_not_join_statements() {
    check_all(&[
        ("a\ntype B = 1\n(c)", "a\n;~~~~~~~~~\n(c)"),
        ("a\ninterface B {}\n`c`", "a\n;~~~~~~~~~~~~~\n`c`"),
        ("a\ntype B = 1\nc", "a\n~~~~~~~~~~\nc"),
        ("let a = b as T\n(c)", "let a = b ;~~~\n(c)"),
        ("let a: T\n[b] = c", "let a;~~\n[b] = c"),
        ("a = b!\nc", "a = b~\nc"),
        (
            "if (a) interface B {}\nelse c",
            "if (a) ;~~~~~~~~~~~~~\nelse c",
        ),
        (
            "import a from 'b'\nimport c, { d } from 'e'\n(c, d)",
            "~~~~~~~~~~~~~~~~~\nimport c, { d } from 'e'\n(c, d)",
        ),
        ("a\nimport b from 'b'\n(c)", "a\n;~~~~~~~~~~~~~~~~\n(c)"),
    ]);
}

#[test]
fn line_ends_do_not_break_expressions() {
    for (source, expected) in [
        (
            "return_ = () => { return <T\n>a }",
            "return_ = () => { return (~\n~a) }",
        ),
        ("(a): {\n} => b", "(a~~~~\n) => b"),
        ("async <\nT>(a: T) => a", "async (\n~~~a~~~) => a"),
        ("() => <T>{ a: 1 }", "() => (~~{ a: 1 })"),
        ("<T>function () {}()", "(~~function () {}())"),
    ] {
        let code = javascript(source);
        assert_eq!(code, expected.replace('~', " "), "{source}");
        parse(&code);
    }
}

#[test]
fn classes_keep_their_members() {
    check_all(&[
        (
            "class A<T> extends B<T> implements C<T>, D {}",
            "class A~~~ extends B~~~ ~~~~~~~~~~~~~~~~~~ {}",
        ),
        (
            "class A extends b<T>(c)<U> {}",
            "class A extends b~~~(c)~~~ {}",
        ),
        ("a = class implements B {}", "a = class ~~~~~~~~~~~~ {}"),
        ("abstract class A {}", "~~~~~~~~ class A {}"),
        (
            "export default abstract class A {}",
            "export default ~~~~~~~~ class A {}",
        ),
        (
            "class A { private a: T = 1; readonly b; static readonly c = 2; #d?: T }",
            "class A { ~~~~~~~ a~~~ = 1; ~~~~~~~~ b; static ~~~~~~~~ c = 2; #d~~~~ }",
        ),
        ("class A { a!: T; b?; c }", "class A { a~~~~; b~; c }"),
        (
            "class A { abstract a: T; b }",
            "class A { ;~~~~~~~~~~~~~ b }",
        ),
        ("class A { declare a: T; b }", "class A { ;~~~~~~~~~~~~ b }"),
        (
            "class A { a(): void; a() {} }",
            "class A { ;~~~~~~~~~ a() {} }",
        ),
        (
            "class A { constructor(a); constructor(a?) {} }",
            "class A { ;~~~~~~~~~~~~~~ constructor(a~) {} }",
        ),
        (
            "class A { [a: string]: T; [b] = 1 }",
            "class A { ;~~~~~~~~~~~~~~ [b] = 1 }",
        ),
        (
            "class A { private static async *a<T>(b: T): U {} }",
            "class A { ~~~~~~~ static async *a~~~(b~~~)~~~ {} }",
        ),
        (
            "class A { get a(): T { return 1 } set a(b: T) {} }",
            "class A { get a()~~~ { return 1 } set a(b~~~) {} }",
        ),
        ("class A { override a() {} }", "class A { ~~~~~~~~ a() {} }"),
        (
            "class A { static { let a: T } }",
            "class A { static { let a~~~ } }",
        ),
        // Members must not run into each other.
        (
            "class A { a = 1\n private [b] = 2 }",
            "class A { a = 1\n ;~~~~~~ [b] = 2 }",
        ),
        ("class A { get: T\n a() {} }", "class A { get;~~\n a() {} }"),
        (
            "class A { a = b as T\n [c]() {} }",
            "class A { a = b ;~~~\n [c]() {} }",
        ),
        (
            "class A { a = 1\n declare b\n [c] }",
            "class A { a = 1\n ;~~~~~~~~\n [c] }",
        ),
    ]);
}

#[test]
fn imports_that_only_types_use_are_dropped() {
    check_all(&[
        (
            "import { a } from 'b'; let c: a;",
            "~~~~~~~~~~~~~~~~~~~~~~ let c~~~;",
        ),
        (
            "import { a, b } from 'c'; b as a;",
            "import { ~~ b } from 'c'; b~~~~~;",
        ),
        (
            "import a, { b } from 'c'; b;",
            "import ~~ { b } from 'c'; b;",
        ),
        (
            "import a, * as b from 'c'; a;",
            "import a~~~~~~~~ from 'c'; a;",
        ),
        (
            "import { a as b } from 'c'; b;",
            "import { a as b } from 'c'; b;",
        ),
        (
            "import 'a'; import {} from 'b';",
            "import 'a'; import {} from 'b';",
        ),
        (
            "import { a } from 'b'; export { a };",
            "import { a } from 'b'; export { a };",
        ),
        (
            "import { a } from 'b'; let c = { a };",
            "import { a } from 'b'; let c = { a };",
        ),
        (
            "import { a } from 'b'; class C implements a {}",
            "~~~~~~~~~~~~~~~~~~~~~~ class C ~~~~~~~~~~~~ {}",
        ),
        (
            "import { a } from 'b'; class C extends a {}",
            "import { a } from 'b'; class C extends a {}",
        ),
        (
            "interface A {} let b; export { A, b };",
            "~~~~~~~~~~~~~~ let b; export { ~~ b };",
        ),
        (
            "interface A {} export default A;",
            "~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~",
        ),
        (
            "interface A {} const A = 1; export { A };",
            "~~~~~~~~~~~~~~ const A = 1; export { A };",
        ),
        (
            "export { type a, b } from 'c';",
            "export { ~~~~~~~ b } from 'c';",
        ),
        (
            "import a from 'b' with { type: 'json' }; a;",
            "import a from 'b' with { type: 'json' }; a;",
        ),
    ]);
    let keep = Options {
        keep_unused_imports: true,
        ..Options::default()
    };
    let source = "import { a, type b } from 'c';";
    let kept = to_javascript(source, &keep).unwrap().code;
    assert_eq!(kept, "import { a,        } from 'c';");
}

#[test]
fn a_file_with_only_imports_of_types_is_a_module() {
    let is_module = |source: &str| {
        to_javascript(source, &Options::default())
            .unwrap()
            .is_module
    };
    assert!(is_module("import type { A } from 'b';"));
    assert!(is_module("export interface A {}"));
    assert!(!is_module("let a = import('b');"));
    assert!(!is_module("declare module 'a' { export type B = 1 }"));
    assert!(!is_module("namespace A { export type B = 1 }"));
}

#[test]
fn text_that_is_not_ascii_keeps_columns_and_bytes() {
    let source = "class A { déjà?: '日本' = 1; 'é'; b: '😀' = 2 }\u{2028}let ñ: É = 1;";
    let code = javascript(source);
    assert_eq!(code.len(), source.len());
    assert_eq!(code.encode_utf16().count(), source.encode_utf16().count());
    for word in ["= 1; 'é'", "= 2 }\u{2028}let", "= 1;"] {
        assert_eq!(code.find(word), source.find(word), "{word}");
    }
    parse(&code);
    check(
        "#!/usr/bin/env x: y\nlet a: T;",
        "#!/usr/bin/env x: y\nlet a~~~;",
    );
    check("\u{feff}let a: T;", "\u{feff}let a~~~;");
}

#[test]
fn errors_say_where() {
    for (source, message, line, column) in [
        ("let a: = 1", "expected a type but found '='", 1, 8),
        ("let a = 1;\n  let b: T U;", "unexpected 'U'", 2, 12),
        (
            "/* é😀 */ @a class B {}",
            "decorators are not supported",
            1,
            11,
        ),
        ("class A { @b c }", "decorators are not supported", 1, 11),
        (
            "class A { f(@b c) {} }",
            "decorators are not supported",
            1,
            13,
        ),
        (
            "class A { accessor b = 1 }",
            "accessor fields are not supported",
            1,
            11,
        ),
        ("a\r\nb\u{2029}'c", "unterminated string", 3, 1),
        (
            "enum A { b = 'c', d }",
            "the member needs a value: the one before it has no number",
            1,
            19,
        ),
        (
            "enum A { 1 }",
            "expected the name of a member but found '1'",
            1,
            10,
        ),
        (
            "function f(private a) {}",
            "only the parameters of a constructor can be properties",
            1,
            12,
        ),
        ("interface A { b c }", "expected ';' but found 'c'", 1, 17),
        (
            "let a = <b>c</b>;",
            "unterminated regular expression",
            1,
            14,
        ),
        (
            "(a, b?)",
            "expected '=>' but found the end of the source",
            1,
            8,
        ),
    ] {
        let error = to_javascript(source, &Options::default()).unwrap_err();
        assert_eq!(error.message, message, "{source}");
        assert_eq!(error.position(source), (line, column), "{source}");
    }
}

#[test]
fn source_that_could_go_on_is_unfinished() {
    let unfinished = |source: &str| match to_javascript(source, &Options::default()) {
        Ok(_) => false,
        Err(error) => error.unfinished,
    };
    for source in [
        "interface A {",
        "enum A {",
        "function f(a: number) {",
        "type A =",
        "let a: B<",
        "class A { private b: T",
        "namespace A {",
        "let a: `b",
        "f<T>(",
        "/* a",
        "(a: T) =>",
    ] {
        assert!(unfinished(source), "{source}");
    }
    for source in [
        "interface A {}",
        "let a: = 1",
        "let a: 'b",
        "a b c",
        "enum A { b",
        "@a",
    ] {
        assert_eq!(unfinished(source), source == "enum A { b", "{source}");
    }
}

#[test]
fn places_in_the_code_are_those_of_the_source() {
    let source = "enum A { b, c = 1 }\nlet d: T = 日本, e = 1 as U;";
    let result = to_javascript(source, &Options::default()).unwrap();
    for word in ["= 1]", "let d", "日本", "e = 1"] {
        let place = result.source_offset(result.code.find(word).unwrap());
        let start: String = word.chars().take(3).collect();
        assert!(source[place..].starts_with(&start), "{word} at {place}");
    }
    assert_eq!(result.source_offset(result.code.len()), source.len());
    // Generated code stands for the place it was made for.
    let generated = result.code.find("(function").unwrap();
    assert_eq!(result.source_offset(generated), 0);
}
