//! What the JavaScript of TypeScript does, on the engine.

use bmux_js::{Runtime, RuntimeOptions};
use bmux_ts::{Options, to_javascript};

/// The value of the source's last expression, as text.
fn run(source: &str) -> String {
    let result = to_javascript(source, &Options::default());
    let code = result.unwrap_or_else(|e| panic!("{source}\n{e}")).code;
    let mut rt = Runtime::new(RuntimeOptions::default());
    match rt.eval_script(&code, "test") {
        Ok(value) => rt.display_value(&value),
        Err(error) => panic!("{source}\nbecame\n{code}\n{error:?}"),
    }
}

fn check_all(table: &[(&str, &str)]) {
    for (source, expected) in table {
        assert_eq!(run(source), *expected, "{source}");
    }
}

const JSON: &str = "const json = (v: unknown): string => JSON.stringify(v);";

#[test]
fn enums_are_objects() {
    check_all(&[
        (
            "enum A { b, c, d = 5, e } `${A.b}${A.c}${A.d}${A.e}${A[5]}${A[6]}`",
            "0156de",
        ),
        (
            "enum A { b = 'x', c = `y` } A.b + A.c + Object.keys(A)",
            "xyb,c",
        ),
        (
            "enum A { b = 1 << 3, c, d = b | c, e = ~d, f, g = -1.5, h } [A.c, A.d, A.e, A.f, A.h] + ''",
            "9,9,-10,-9,-0.5",
        ),
        (
            "enum A { b = 'x' + 'y', c = 2 ** 3 ** 0, d, e = 7 % 4 - 1, f } [A.b, A.d, A.f] + Object.keys(A).length",
            "xy,3,37",
        ),
        (
            "enum A { b = 'abc'.length, c = Math.max(1, 2) } A[3] + A[2]",
            "bc",
        ),
        (
            "enum A { 'b-c', \"d'e\" = 2, ['f'], g = A['b-c'] } A['b-c'] + A[3] + A.g",
            "0f0",
        ),
        (
            "enum A { b = 1 } enum A { c = b + 1, d } A.c + A[1] + A.d",
            "2b3",
        ),
        (
            "enum A { b = 3 } enum B { c = A.b * 2, d, e = A['b'], f } [B.d, B.f] + ''",
            "7,4",
        ),
        (
            "const enum A { b = 0xff, c, d = 1_000, e, f = 0b11, g } [A.c, A.e, A.g] + ''",
            "256,1001,4",
        ),
        (
            "enum A { b = 1 / 0, c, d = NaN, e } [A.c, A.e] + ''",
            "Infinity,NaN",
        ),
        (
            "enum A { b = 1e21, c, d = 0.1, e } [A.c, A.e] + ''",
            "1e+21,1.1",
        ),
        (
            "enum A { b, c = ((x: number) => x + b + 4)(1), d = (1 as number) } [A.c, A.d] + ''",
            "5,1",
        ),
        ("function f() { enum A { b = 1 } return A } f().b", "1"),
        (
            "let r = 0; { enum A { b = 1 } r = A.b } r + typeof A",
            "1undefined",
        ),
        ("enum A {} JSON.stringify(A)", "{}"),
        (
            "enum A { 'b\u{2028}' = 1, 'c\\\nd' } Object.values(A) + ''",
            "b\u{2028},cd,1,2",
        ),
        // As the names of JavaScript, not the enum's.
        ("const b = 7; enum A { a = b, c = a } A.c", "7"),
        (
            "enum A { b = 1, c = { b: 2 }.b, d = 'b'.length } `${A.c}${A.d}`",
            "21",
        ),
    ]);
}

#[test]
fn enums_keep_their_lines() {
    let source = "enum A {\n  // one\n  b = 1, // two\n  c\n  ,\n}\nnew Error().stack";
    let code = to_javascript(source, &Options::default()).unwrap().code;
    assert_eq!(code.lines().count(), source.lines().count());
    assert!(run(source).contains("test:7:1"), "{}", run(source));
}

#[test]
fn parameter_properties_are_fields() {
    check_all(&[
        (
            "class A { constructor(public a: number, private readonly b = a + 1, c?: T) {} } JSON.stringify(new A(1))",
            "{\"a\":1,\"b\":2}",
        ),
        (
            "class A { constructor(readonly a) { this.a += 1 } } new A(1).a",
            "2",
        ),
        (
            "class A { constructor(private a) { 'use strict'\n this.b = a } b } JSON.stringify(new A(1))",
            "{\"a\":1,\"b\":1}",
        ),
        (
            "class A { x = 1 } class B extends A { constructor(private a) { super(); this.x += a } } JSON.stringify(new B(2))",
            "{\"x\":3,\"a\":2}",
        ),
        (
            "class A {} class B extends A { constructor(public a, b) { if (b) { super() } else { (() => super())() } } } new B(1, 0).a + new B(2, 1).a",
            "3",
        ),
        (
            "class A { constructor(override = 1, public readonly) { this.c = override } c } JSON.stringify(new A(2, 3))",
            "{\"readonly\":3,\"c\":2}",
        ),
        (
            "class A { constructor(a: T); constructor(protected a: any) {} } new A(4).a",
            "4",
        ),
        (
            "new (class { constructor(public a = class { constructor(public b = 5) {} }) {} })().a.name",
            "a",
        ),
    ]);
}

#[test]
fn namespaces_are_objects() {
    check_all(&[
        (
            &format!(
                "{JSON} namespace A {{ export const b = 1; const c = 2; export function d() {{ return b + c }} export class E {{}} }} json(A) + A.d() + typeof A.E + typeof A.c"
            ),
            "{\"b\":1}3functionundefined",
        ),
        (
            "namespace A { export let b = 1; export function c() { b++ } } A.c(); A.b += 5; A.c(); A.b",
            "8",
        ),
        ("namespace A.B.C { export const d = 1 } A.B.C.d", "1"),
        (
            "namespace A { export const { b, c: [d], ...e } = { b: 1, c: [2], f: 3 } } [A.b, A.d, A.e.f] + ''",
            "1,2,3",
        ),
        (
            "namespace A { export namespace B { export const c = 1 } export enum D { e = 2 } } A.B.c + A.D.e + A.D[2]",
            "3e",
        ),
        (
            "namespace A { export const b = 1 } namespace A { export const c = b + 1 } A.b + A.c",
            "3",
        ),
        (
            "namespace A.B { export function c() { return 5 } } namespace A { export const d = B.c() } A.d",
            "5",
        ),
        (
            "function A() { return A.b } namespace A { export let b = 3 } A()",
            "3",
        ),
        (
            "class A { static b = 1 } namespace A { export const c = A.b + 1 } A.c",
            "2",
        ),
        (
            "enum A { b } namespace A { export function c() { return A.b } } A.c()",
            "0",
        ),
        ("namespace A { export class A {} } typeof A.A", "function"),
        (
            "namespace A { export interface B {} } typeof A",
            "undefined",
        ),
        (
            "namespace A { export const b = 1 } import c = A; import d = A.b; c.b + d",
            "2",
        ),
        (
            "namespace A { export namespace B { export const c = 4 } } namespace D { export import E = A.B; import F = E; export const g = F.c } D.E.c + D.g",
            "8",
        ),
        ("module A { export var b = 1, c; } A.c = 2; A.b + A.c", "3"),
        (
            "function f() { namespace A { export const b = 1 } return A.b } f()",
            "1",
        ),
        (
            "let r = 1\nnamespace A { export const b = 1 }\n(r + A.b)",
            "2",
        ),
    ]);
}

#[test]
fn a_changing_name_of_another_block_is_an_error() {
    let source = "namespace A { export let b = 1 } namespace A { b++ }";
    let error = to_javascript(source, &Options::default()).unwrap_err();
    assert_eq!(
        error.message,
        "'b' is of another block of the namespace: write 'A.b'"
    );
    assert_eq!(error.offset, 47);
}

#[test]
fn commonjs_forms_become_requires() {
    let run = |source: &str| {
        run(&format!(
            "var module = {{ exports: null }}, require = (n) => ({{ n }});\n{source}"
        ))
    };
    assert_eq!(run("import a = require('b'); a.n"), "b");
    assert_eq!(run("class A {}\nexport = A;\nmodule.exports.name"), "A");
}

#[test]
fn programs_do_what_they_say() {
    check_all(&[
        // Blanks that would change what the code means.
        ("let a = 1 as number\n;[2].length; a", "1"),
        (
            "let a = (b: number): {\n c: number } => ({ c: b }); a(3).c",
            "3",
        ),
        ("const a = () => <any>{ b: 1 }; a().b", "1"),
        ("(1 + 2 as number * 3) + ''", "9"),
        ("function f() { return <string\n>'a' } f()", "a"),
        (
            "const f = <T,>(a: T): T => a; f<number>(1) + f<string>('b')",
            "1b",
        ),
        ("let t = true, b = 5; const c = 7; t ? (b) : c => 1", "5"),
        ("const a = { b: { c: () => 6 } } as any; a?.b!.c!()", "6"),
        (
            "class A<T> { #a?: T; private static b = 2; get c(): number { return A.b } } new A<string>().c",
            "2",
        ),
        (
            "function a(b: string): string; function a(b: any) { return b + 1 } a('x')",
            "x1",
        ),
        (
            "abstract class A { abstract a(): number; b() { return this.a() } } class B extends A { a() { return 3 } } new B().b()",
            "3",
        ),
        ("var a = 6, b = 2, g = 1; a / b / g; a! / b! / g!", "3"),
        ("var a = 1, b = 2, c = 3; String((a<b) > (c))", "false"),
        (
            "class A { a: number; b = 1 } Object.keys(new A()) + ''",
            "a,b",
        ),
    ]);
}
