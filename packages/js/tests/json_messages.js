// What JSON.parse and JSON.stringify say of what they refuse. The last value is a text of lines;
// json_messages.txt has what Node 24 makes of this file.
(() => {
const lines = [];
const said = (f) => {
  try { f(); return 'nothing'; } catch (e) { return e.name + ': ' + e.message; }
};
const texts = [undefined,{},[],()=>1,'undefined','[object Object]','[object Array]','[object Foo]','[object','NaN','Infinity','-Infinity','-','-a','-"','- 1','01','-01','00','1.','1.a','1.,','1e','1e+','1ea','1e-"','1 2','1 "a"','1 a','1,','"a" "b"','"a"1','"a','"a\n"','"\t"','"\\','"\\x"','"\\u"','"\\u12"','"\\u12','"\\u12g4"','"\\ud800','"a\\','\\','"\u0000"','\u0000','\u00e9','\ud83d\ude00','[\ud83d\ude00]','"\ud83d\ude00\n"','{','{ ','{"','{"a','{"a"','{"a" ','{"a"x','{"a"1','{"a""b"','{"a":','{"a": ','{"a":}','{"a":,','{"a":x','{"a":1 ','{"a":1x','{"a":1"b"','{"a":1 2','{"a":1,','{"a":1, ','{"a":1,}','{"a":1,b','{"a":1,1','{"a":1,]','{1:2}','{,','{]','{"a":1]','{"a":1}}','{"a":1}x','{"a":1} 2','{"a":1} "x"','[','[ ','[1','[1 ','[1 2','[1 "a"','[1 a','[1}','[1,','[1, ','[1,]','[,','[}','[1]]','t','tr','tru','trux','tru ','true1','truefalse','f','falsy','n','nul','nulL','nu"','tr1','[tr','[tr]','{"a":tr}','\'a\'',"{'a':1}",'\ufeff{}','\u00a01','\u2028','// c\n1','/* */','[1,2,3,4,5,6,7,8,9,10,11,12,x,13,14,15,16,17,18]','{"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa":1\n,\n\r\n  "b":?','{\n\n\n"a":1\r\n\r"b"}','{\r"a":1\r"b"}','{\u2028','<!DOCTYPE html><html><head></head></html>','{"a":<!DOCTYPE html><html><head></head></html>}','x'.repeat(39),'x'.repeat(40),'x'.repeat(41),'','  ','\n',' x','\nx','\n  1 1','"a\\','{"a\n":1}','{"a\\q":1}','{"\\u00"','[1.]','[1.','[1e','[-','[-]','[-,','[1.5.5]','+1','.5','0x10','1_000','[0123]','[0 1]','{"a":01}','null null','null,','nulla','"a"a','"\\中"','"\\é"','[]1','[] a','{}[','{}"','{} ,','tr-','0-','[t"a"','"\u2028" x','"\u2028\n" ','\u2028x','{"a":1}\u2028',' undefined','undefined ','NaN1','nudefined','NaN,','Infinit','xx\ud800','\ud800'+'x'.repeat(30),'[\r\n\r\n\n\rx 1,2','[1\r\n\r\n\n\rx 1,2'];
for (const text of texts) {
  lines.push(JSON.stringify(String(text)) + ' => ' + JSON.stringify(said(() => JSON.parse(text))));
}
// The part of the text that is shown.
for (const before of [0, 5, 8, 9, 10, 11, 12, 20]) {
  for (const after of [0, 5, 7, 8, 9, 10, 11, 12, 20]) {
    const text = '[' + ' '.repeat(before) + '?' + 'b'.repeat(after);
    lines.push(before + ' ' + after + ' ' + said(() => JSON.parse(text)));
  }
}
const S = (o, ...more) => () => JSON.stringify(o, ...more);
const v = (title, f) => lines.push(title + ' => ' + said(f));
for(let d=1;d<9;d++){const r={};let c=r;for(let i=1;i<d;i++)c=c['k'+i]={};c.last=r;v('len '+d,S(r));const t={up:{in:r}};v('outer len '+d,S(t))}
{const o=Object.create(null);o.a=o;v('null proto',S(o))}
{const o=new (class{});o.a=o;v('anon class',S(o))}
{const X=class{};const o=new X;o.a=o;v('named by var',S(o))}
{const o=new Map;o.a=o;v('map',S(o))}
{const o=new Error('x');o.a=o;v('error',S(o))}
{const o={constructor:function Foo(){}};o.a=o;v('own constructor fn',S(o))}
{function F(){};F.prototype={x:1,constructor:F};const o=new F;o.a=o;v('proto w constructor',S(o))}
{const o=Object.create({a:1});o.a=o;v('Object.create',S(o))}
{class A{};class B extends A{};const o=new B;o.a=o;v('subclass',S(o))}
{class A{get [Symbol.toStringTag](){return 'T'}};const o=new A;o.a=o;v('tag',S(o))}
{const o=new Proxy({},{});o.a=o;v('proxy',S(o))}
{const o={};o.a={toJSON(){return o}};v('toJSON',S(o))}
{const o=[];o[3]=[[o]];v('arrays',S(o))}
{const o={};o["it's"]=o;v('quote key',S(o))}
{const o={};o['']=o;v('empty key',S(o))}
{const o={};o['5']=o;v('index key',S(o))}
{const o={};o['a\nb']=o;v('nl key',S(o))}
{const o={};o['\ud800']=o;v('surrogate key',S(o))}
{const o={a:1};v('replacer2',()=>JSON.stringify({q:{z:1}},(k,v)=>k=='z'?o:k=='a'?o:v))}
{const o={};o.a=o;const p=Object.setPrototypeOf(o,Array.prototype);v('proto array',S(p))}
{const o=Object.setPrototypeOf({},{constructor:{name:'Q'}});o.a=o;v('constructor no fn',S(o))}
{const o={b:1};o.a=o;v('allow',S(o,['a']));v('gap',S(o,null,2))}
{const o=new Uint8Array(1);o.x=o;v('ta',S(o))}
{const o=new Date;o.toJSON=undefined;o.x=o;v('date',S(o))}
{const g=(function*(){})();g.x=g;v('gen',S(g))}
{const p=Promise.resolve();p.x=p;v('promise',S(p))}
{const p=new (class Långt{});p.x=p;v('non ascii',S(p))}
{const p=new (class 中{});p.x=p;v('wide',S(p))}
{const p=Object.create(new (class Q{}));p.x=p;v('proto is instance',S(p))}
{const K=(()=>class{})();const p=new K;p.x=p;v('truly anon',S(p))}
{const o={};let c=o;for(let i=0;i<6;i++){c.a=[];c.a[i]={};c=c.a[i]}c.z=o;v('mixed long',S(o))}

return lines.join('\n');
})()
