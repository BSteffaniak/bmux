//! Popovers and dialogs: over the page wherever they are in it, closed by Escape and by clicks
//! elsewhere, and the same for the user, for buttons and for scripts.

#![cfg(feature = "native")]

use std::time::Duration;

use bmux_html::models::{CellPoint, InputEvent, LayoutSnapshot, Modifiers, PagePolicy, Viewport};
use bmux_html::{Document, HtmlEngine};

const VIEWPORT: Viewport = Viewport::new(60, 20);

fn load(source: &str) -> Document {
    let source = format!("<!DOCTYPE html>{source}");
    let document = (HtmlEngine::native().load(&source, None, PagePolicy::default())).unwrap();
    let _ = document.layout(VIEWPORT);
    document
}

/// What of `texts` shows, the lowest first.
fn shown(document: &Document, texts: &[&str]) -> Vec<String> {
    let snapshot = document.layout(VIEWPORT);
    (snapshot.runs.iter())
        .filter_map(|run| texts.iter().find(|text| run.text.contains(**text)))
        .map(ToString::to_string)
        .collect()
}

fn origin(snapshot: &LayoutSnapshot, text: &str) -> CellPoint {
    (snapshot.runs.iter().find(|run| run.text.contains(text)))
        .unwrap_or_else(|| panic!("{text}: {:?}", snapshot.runs))
        .origin
}

fn click(document: &Document, text: &str) {
    let point = origin(&document.layout(VIEWPORT), text);
    document.dispatch(InputEvent::Click { point }).unwrap();
}

fn escape(document: &Document) {
    document
        .dispatch(InputEvent::Key {
            key: "Escape".into(),
            modifiers: Modifiers::default(),
        })
        .unwrap();
}

#[test]
fn buttons_open_popovers_without_a_script() {
    let document = load(
        "<button popovertarget=menu>Open</button><p>elsewhere</p>
         <div style='overflow:hidden;height:16px;opacity:0.5;transform:translateX(0)'>
         <div id=menu popover>menu <button popovertarget=sub>more</button></div></div>
         <div id=sub popover style='inset:auto;top:0;right:0;margin:0'>submenu</div>",
    );
    let all = ["menu ", "submenu"];
    assert_eq!(shown(&document, &all), [""; 0]);
    click(&document, "Open");
    assert_eq!(shown(&document, &all), ["menu "]);
    // (Nothing around it clips it, and it is as tall as what is in it: in the middle.)
    let menu = origin(&document.layout(VIEWPORT), "menu ");
    assert!((8..12).contains(&menu.row), "{menu:?}");
    click(&document, "more");
    assert_eq!(shown(&document, &all), ["menu ", "submenu"]);
    // Escape closes the topmost, a click elsewhere all.
    escape(&document);
    assert_eq!(shown(&document, &all), ["menu "]);
    click(&document, "more");
    click(&document, "elsewhere");
    assert_eq!(shown(&document, &all), [""; 0]);
    // Its own button closes it again.
    click(&document, "Open");
    click(&document, "Open");
    assert_eq!(shown(&document, &all), [""; 0]);
}

#[test]
fn a_modal_dialog_blocks_the_page() {
    let document = load(
        "<style>#high { position: relative; z-index: 999999 }</style>
         <button id=high popovertarget=p>Behind</button><div id=p popover=manual>opened</div>
         <button commandfor=d command=show-modal>Ask</button>
         <dialog id=d><form method=dialog>Sure? <button value=yes>Yes</button></form></dialog>",
    );
    click(&document, "Ask");
    assert_eq!(shown(&document, &["Sure?", "Behind"]), ["Behind", "Sure?"]);
    click(&document, "Behind");
    assert_eq!(shown(&document, &["opened", "Sure?"]), ["Sure?"]);
    // Tab stays in it.
    let step = document.focus_step(None, false).unwrap().unwrap();
    let again = (document.focus_step(Some(step.focusable.node), false)).unwrap();
    assert_eq!(again.unwrap().focusable.node, step.focusable.node);
    click(&document, "Yes");
    assert_eq!(shown(&document, &["Sure?"]), [""; 0]);
    click(&document, "Behind");
    assert_eq!(shown(&document, &["opened"]), ["opened"]);
    click(&document, "Ask");
    assert_eq!(shown(&document, &["Sure?"]), ["Sure?"]);
    escape(&document);
    assert_eq!(shown(&document, &["Sure?"]), [""; 0]);
}

#[test]
fn what_takes_no_pointer_lets_clicks_through() {
    let document = load(
        "<button popovertarget=p>Under</button><div id=p popover>opened</div>
         <div style='position:fixed;inset:0;pointer-events:none'></div>
         <div inert><button popovertarget=q>Inert</button></div><div id=q popover>never</div>",
    );
    click(&document, "Inert");
    assert_eq!(shown(&document, &["never"]), [""; 0]);
    click(&document, "Under");
    assert_eq!(shown(&document, &["opened"]), ["opened"]);
}

#[cfg(any(feature = "bmux_js", feature = "quickjs"))]
mod scripts {
    use super::*;

    fn evaluate(document: &Document, script: &str) -> String {
        document.evaluate(script).unwrap()
    }

    fn settle(document: &Document) {
        for ms in 1..5 {
            document.tick(Duration::from_millis(ms * 20)).unwrap();
        }
    }

    const LOG: &str = "<script>
        const log = [];
        for (const el of document.querySelectorAll('[popover], dialog')) {
          for (const type of ['beforetoggle', 'toggle', 'cancel', 'close', 'command']) {
            el.addEventListener(type, (e) => log.push([el.id, type, e.newState || e.command || ''].join(' ').trim()));
          }
        }
        const told = () => log.splice(0).join(', ');
        const error = (f) => { try { f(); return 'none'; } catch (e) { return e.name; } };
      </script>";

    #[test]
    fn scripts_show_and_hide_popovers() {
        let document = load(&format!(
            "<button id=b popovertarget=a>b</button><div id=a popover>first</div>
             <div id=c popover>second</div><p id=p>p</p>{LOG}"
        ));
        assert_eq!(
            evaluate(
                &document,
                "a.popover + b.popoverTargetElement.id + b.popoverTargetAction + p.popover"
            ),
            "autoatogglenull"
        );
        assert_eq!(
            evaluate(&document, "error(() => p.showPopover())"),
            "NotSupportedError"
        );
        evaluate(&document, "a.showPopover(); c.showPopover()");
        settle(&document);
        // (`toggle` comes once for what happened before it.)
        assert_eq!(
            evaluate(&document, "told()"),
            "a beforetoggle open, c beforetoggle open, a beforetoggle closed, a toggle closed, c toggle open"
        );
        assert_eq!(shown(&document, &["first", "second"]), ["second"]);
        assert_eq!(
            evaluate(
                &document,
                "c.matches(':popover-open') + ' ' + c.togglePopover()"
            ),
            "true false"
        );
        evaluate(
            &document,
            "a.addEventListener('beforetoggle', (e) => e.preventDefault(), { once: true }); a.showPopover()",
        );
        assert_eq!(evaluate(&document, "a.matches(':popover-open')"), "false");
        evaluate(&document, "window.gone = a; a.showPopover(); a.remove()");
        assert_eq!(
            evaluate(&document, "gone.matches(':popover-open')"),
            "false"
        );
        assert_eq!(shown(&document, &["first", "second"]), [""; 0]);
    }

    #[test]
    fn scripts_and_users_close_dialogs() {
        let document = load(&format!(
            "<button id=b>b</button><dialog id=d>asked <input id=i><button id=x>x</button></dialog>{LOG}"
        ));
        evaluate(&document, "b.focus(); d.showModal()");
        assert_eq!(
            evaluate(
                &document,
                "[document.activeElement.id, d.open, d.matches(':modal'), d.closedBy, error(() => d.show())].join()"
            ),
            "i,true,true,closerequest,InvalidStateError"
        );
        escape(&document);
        settle(&document);
        assert_eq!(
            evaluate(&document, "told()"),
            "d beforetoggle open, d cancel, d beforetoggle closed, d toggle closed, d close"
        );
        assert_eq!(
            evaluate(&document, "document.activeElement.id + d.open"),
            "bfalse"
        );
        evaluate(&document, "d.showModal(); d.close('done')");
        assert_eq!(
            evaluate(&document, "d.returnValue + document.activeElement.id"),
            "doneb"
        );
        // The page may keep it open, and say that a click outside closes it.
        evaluate(
            &document,
            "d.closedBy = 'any'; d.addEventListener('cancel', (e) => e.preventDefault(), { once: true }); d.showModal()",
        );
        let corner = || InputEvent::Click {
            point: CellPoint::new(0, 0),
        };
        document.dispatch(corner()).unwrap();
        assert_eq!(evaluate(&document, "d.open"), "true");
        document.dispatch(corner()).unwrap();
        assert_eq!(evaluate(&document, "d.open"), "false");
    }

    #[test]
    fn commands_reach_what_they_are_for() {
        let document = load(&format!(
            "<button id=b commandfor=d command=show-modal>Ask</button>
             <button id=own commandfor=d command=--mine>Own</button><dialog id=d>asked</dialog>{LOG}"
        ));
        click(&document, "Own");
        assert_eq!(
            evaluate(&document, "told() + d.open"),
            "d command --minefalse"
        );
        evaluate(&document, "b.click()");
        assert_eq!(
            evaluate(
                &document,
                "d.matches(':modal') + b.command + b.commandForElement.id"
            ),
            "trueshow-modald"
        );
    }

    #[test]
    fn tables_have_rows_and_cells() {
        let document = load(
            "<table id=t><tfoot><tr id=f><td>f</tfoot><tbody><tr id=r1><th>1<td id=c>2<tr id=r2><td>3<table><tr><td>in</table></table>
             <a id=a rel='x y'></a><output id=o for='a b'></output>",
        );
        for (script, expected) in [
            ("[...t.rows].map((r) => r.id).join()", "r1,r2,f"),
            (
                "[r1.rowIndex, r2.sectionRowIndex, f.rowIndex, f.sectionRowIndex, c.cellIndex, r1.cells.length, t.tBodies.length, c.colSpan].join()",
                "0,1,2,0,1,2,1,1",
            ),
            (
                "t.tHead + ' ' + t.createTHead().localName + ' ' + (t.tHead === t.createTHead()) + ' ' + t.tFoot.rows.length",
                "null thead true 1",
            ),
            (
                "t.tHead.insertRow().insertCell().textContent = 'h'; t.rows[0].cells[0].textContent + t.rows.length",
                "h4",
            ),
            (
                "const row = t.insertRow(2); row.id = 'n'; [...t.rows].map((r) => r.id).join()",
                ",r1,n,r2,f",
            ),
            (
                "t.deleteRow(-1); r1.deleteCell(0); t.rows.length + r1.textContent.trim()",
                "42",
            ),
            (
                "t.createCaption().textContent = 'cap'; t.firstChild === t.caption",
                "true",
            ),
            (
                "t.deleteCaption(); let e; try { t.insertRow(9) } catch (x) { e = x.name } e + t.caption",
                "IndexSizeErrornull",
            ),
            ("a.relList.contains('y') + ' ' + o.htmlFor.length", "true 2"),
        ] {
            assert_eq!(
                evaluate(&document, &format!("{{ {script} }}")),
                expected,
                "{script}"
            );
        }
    }
}
