// The measures of SVG elements that scripts ask for (see `svg` in the prelude).
(function (H, env) {
  "use strict";
  const { ID, styleOf, splitDeclarations, DOMRect, DOMPoint, DOMMatrix, SVGElement } = env;
  function num(el, name, fallback) {
    const v = parseFloat(el.getAttribute(name));
    return isFinite(v) ? v : fallback === undefined ? 0 : fallback;
  }
  function cssNumber(el, name) {
    for (let e = el; e && e[ID] !== undefined && H.kind(e[ID]) === 1; e = e.parentElement) {
      const inline = H.kind(e[ID]) === 1 ? styleOf(e).getPropertyValue(name) : "";
      const attr = e.getAttribute(name);
      const v = parseFloat(inline || attr);
      if (isFinite(v)) return v;
    }
    return NaN;
  }
  function fontSizeOf(el) {
    const v = cssNumber(el, "font-size");
    return isFinite(v) && v > 0 ? v : 16;
  }
  // The rules of an SVG's own <style> elements, as [selector, declarations] pairs (cached by
  // their text), so script measurement sees the fonts the SVG renderer applies.
  const svgRuleCache = new Map();
  function svgRules(root) {
    if (!root) return [];
    const text = Array.from(root.querySelectorAll("style"), (s) => s.textContent).join("\n");
    if (!text) return [];
    let rules = svgRuleCache.get(text);
    if (!rules) {
      rules = [];
      const body = text.replace(/\/\*[\s\S]*?\*\//g, "");
      const re = /([^{}@]+)\{([^{}]*)\}/g;
      let match;
      while ((match = re.exec(body))) rules.push([match[1].trim(), splitDeclarations(match[2])]);
      if (svgRuleCache.size > 64) svgRuleCache.clear();
      svgRuleCache.set(text, rules);
    }
    return rules;
  }
  // A font property of an SVG element as the renderer cascades it: inline style, then the
  // SVG's own style rules, then the presentation attribute, inherited up the tree.
  function svgFontProp(el, name) {
    let root = el;
    while (root.parentElement instanceof SVGElement) root = root.parentElement;
    const rules = svgRules(root);
    for (let e = el; e && e instanceof SVGElement; e = e.parentElement) {
      const inline = styleOf(e).getPropertyValue(name);
      if (inline && inline !== "inherit") return inline.trim();
      let ruled = "";
      for (const [selector, decls] of rules) {
        let hit = false;
        try { hit = e.matches(selector); } catch (err) { hit = false; }
        if (!hit) continue;
        for (const [n, v] of decls) if (n === name) ruled = v;
      }
      if (ruled && ruled !== "inherit") return ruled.trim();
      const attr = e.getAttribute(name);
      if (attr && attr !== "inherit") return attr.trim();
    }
    return "";
  }
  // The CSS font an SVG text element is set in (`serif`, the renderer's default family,
  // when none is given).
  function svgFont(el, size) {
    const style = svgFontProp(el, "font-style");
    const weight = svgFontProp(el, "font-weight");
    const family = svgFontProp(el, "font-family") || "serif";
    return [style === "normal" ? "" : style, weight === "normal" ? "" : weight, size + "px", family].filter(Boolean).join(" ");
  }
  function measureSvgText(el, text) {
    return H.measure(svgFont(el, fontSizeOf(el)), String(text))[0];
  }
  function textWidth(el) { return measureSvgText(el, el.textContent); }

  function svgTransform(text) {
    let m = [1, 0, 0, 1, 0, 0];
    if (!text) return m;
    const mul = (a, b) => [a[0] * b[0] + a[2] * b[1], a[1] * b[0] + a[3] * b[1], a[0] * b[2] + a[2] * b[3], a[1] * b[2] + a[3] * b[3], a[0] * b[4] + a[2] * b[5] + a[4], a[1] * b[4] + a[3] * b[5] + a[5]];
    const re = /(matrix|translate|scale|rotate|skewX|skewY)\s*\(([^)]*)\)/g;
    let match;
    while ((match = re.exec(text))) {
      const a = match[2].split(/[\s,]+/).filter(Boolean).map(Number);
      let t;
      switch (match[1]) {
        case "matrix": t = a.length === 6 ? a : [1, 0, 0, 1, 0, 0]; break;
        case "translate": t = [1, 0, 0, 1, a[0] || 0, a[1] || 0]; break;
        case "scale": t = [a[0], 0, 0, a.length > 1 ? a[1] : a[0], 0, 0]; break;
        case "rotate": {
          const r = ((a[0] || 0) * Math.PI) / 180, c = Math.cos(r), s = Math.sin(r);
          t = [c, s, -s, c, 0, 0];
          if (a.length === 3) t = mul(mul([1, 0, 0, 1, a[1], a[2]], t), [1, 0, 0, 1, -a[1], -a[2]]);
          break;
        }
        case "skewX": t = [1, 0, Math.tan(((a[0] || 0) * Math.PI) / 180), 1, 0, 0]; break;
        case "skewY": t = [1, Math.tan(((a[0] || 0) * Math.PI) / 180), 0, 1, 0, 0]; break;
      }
      m = mul(m, t);
    }
    return m;
  }

  function pathPoints(d) {
    const pts = [];
    const tokens = String(d || "").match(/[a-zA-Z]|-?\d*\.?\d+(?:e[-+]?\d+)?/gi) || [];
    let i = 0, cmd = "", x = 0, y = 0, sx = 0, sy = 0;
    const n = () => parseFloat(tokens[i++]);
    while (i < tokens.length) {
      if (/[a-zA-Z]/.test(tokens[i])) cmd = tokens[i++];
      const rel = cmd === cmd.toLowerCase();
      const C = cmd.toUpperCase();
      if (C === "Z") { x = sx; y = sy; pts.push([x, y]); continue; }
      const take = { M: 2, L: 2, T: 2, H: 1, V: 1, C: 6, S: 4, Q: 4, A: 7 }[C];
      if (!take || i + take > tokens.length) break;
      const a = [];
      for (let k = 0; k < take; k++) a.push(n());
      if (C === "H") { x = rel ? x + a[0] : a[0]; }
      else if (C === "V") { y = rel ? y + a[0] : a[0]; }
      else if (C === "A") { x = rel ? x + a[5] : a[5]; y = rel ? y + a[6] : a[6]; }
      else {
        for (let k = 0; k + 1 < take - 2; k += 2) pts.push([rel ? x + a[k] : a[k], rel ? y + a[k + 1] : a[k + 1]]);
        x = rel ? x + a[take - 2] : a[take - 2];
        y = rel ? y + a[take - 1] : a[take - 1];
      }
      pts.push([x, y]);
      if (C === "M") { sx = x; sy = y; cmd = rel ? "l" : "L"; }
    }
    return pts;
  }
  function pathLength(el) {
    const tag = el.localName;
    if (tag === "line") return Math.hypot(num(el, "x2") - num(el, "x1"), num(el, "y2") - num(el, "y1"));
    const pts = tag === "path" ? pathPoints(el.getAttribute("d")) : [];
    let len = 0;
    for (let k = 1; k < pts.length; k++) len += Math.hypot(pts[k][0] - pts[k - 1][0], pts[k][1] - pts[k - 1][1]);
    return len;
  }
  function pointAtLength(el, d) {
    const pts = pathPoints(el.getAttribute("d"));
    let left = d;
    for (let k = 1; k < pts.length; k++) {
      const seg = Math.hypot(pts[k][0] - pts[k - 1][0], pts[k][1] - pts[k - 1][1]);
      if (left <= seg && seg > 0) {
        const t = left / seg;
        return new DOMPoint(pts[k - 1][0] + (pts[k][0] - pts[k - 1][0]) * t, pts[k - 1][1] + (pts[k][1] - pts[k - 1][1]) * t);
      }
      left -= seg;
    }
    const last = pts[pts.length - 1] || [0, 0];
    return new DOMPoint(last[0], last[1]);
  }

  // Bounding box in the element's own user space.
  function svgBBox(el) {
    const tag = el.localName;
    let box = null;
    const fromPoints = (pts) => {
      if (!pts.length) return new DOMRect(0, 0, 0, 0);
      let x0 = Infinity, y0 = Infinity, x1 = -Infinity, y1 = -Infinity;
      for (const [x, y] of pts) { x0 = Math.min(x0, x); y0 = Math.min(y0, y); x1 = Math.max(x1, x); y1 = Math.max(y1, y); }
      return new DOMRect(x0, y0, x1 - x0, y1 - y0);
    };
    switch (tag) {
      case "rect": case "image": case "foreignObject": case "use":
        box = new DOMRect(num(el, "x"), num(el, "y"), num(el, "width"), num(el, "height"));
        break;
      case "svg":
        if (el.parentElement && !(el.parentElement instanceof SVGElement)) {
          const vb = el.viewBox.baseVal;
          box = unionChildren(el) || (vb ? new DOMRect(vb.x, vb.y, vb.width, vb.height) : new DOMRect(0, 0, num(el, "width"), num(el, "height")));
        } else box = new DOMRect(num(el, "x"), num(el, "y"), num(el, "width"), num(el, "height"));
        break;
      case "circle": { const r = num(el, "r"); box = new DOMRect(num(el, "cx") - r, num(el, "cy") - r, 2 * r, 2 * r); break; }
      case "ellipse": { const rx = num(el, "rx"), ry = num(el, "ry"); box = new DOMRect(num(el, "cx") - rx, num(el, "cy") - ry, 2 * rx, 2 * ry); break; }
      case "line": box = fromPoints([[num(el, "x1"), num(el, "y1")], [num(el, "x2"), num(el, "y2")]]); break;
      case "polygon": case "polyline": {
        const n = (el.getAttribute("points") || "").split(/[\s,]+/).filter(Boolean).map(Number);
        const pts = [];
        for (let k = 0; k + 1 < n.length; k += 2) pts.push([n[k], n[k + 1]]);
        box = fromPoints(pts);
        break;
      }
      case "path": box = fromPoints(pathPoints(el.getAttribute("d"))); break;
      case "text": case "tspan": case "textPath": {
        const size = fontSizeOf(el);
        const m = H.measure(svgFont(el, size), el.textContent);
        let x = num(el, "x"), y = num(el, "y");
        const anchor = cssAttr(el, "text-anchor");
        if (anchor === "middle") x -= m[0] / 2;
        else if (anchor === "end") x -= m[0];
        const dy = parseFloat(el.getAttribute("dy")) || 0;
        const em = /em$/.test(el.getAttribute("dy") || "") ? dy * size : dy;
        const baseline = cssAttr(el, "dominant-baseline") || cssAttr(el, "alignment-baseline");
        let top = y + em - m[3];
        if (baseline === "middle" || baseline === "central") top = y + em - (m[3] + m[4]) / 2;
        else if (baseline === "hanging" || baseline === "text-before-edge") top = y + em;
        box = new DOMRect(x, top, m[0], m[3] + m[4]);
        break;
      }
      default:
        box = unionChildren(el) || new DOMRect(0, 0, 0, 0);
    }
    return box;
  }
  function cssAttr(el, name) {
    for (let e = el; e && e instanceof SVGElement; e = e.parentElement) {
      const v = styleOf(e).getPropertyValue(name) || e.getAttribute(name);
      if (v) return v.trim();
    }
    return "";
  }
  function unionChildren(el) {
    let out = null;
    for (const c of el.children) {
      if (!(c instanceof SVGElement) || c.localName === "defs" || c.localName === "style" || c.localName === "title" || c.localName === "marker" || c.localName === "clipPath") continue;
      if (c.getAttribute("display") === "none") continue;
      const b = svgBBox(c);
      if (!b || (b.width === 0 && b.height === 0 && c.localName !== "text")) continue;
      const m = svgTransform(c.getAttribute("transform"));
      const corners = [[b.x, b.y], [b.x + b.width, b.y], [b.x, b.y + b.height], [b.x + b.width, b.y + b.height]].map(([x, y]) => [m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]]);
      const xs = corners.map((p) => p[0]), ys = corners.map((p) => p[1]);
      const r = new DOMRect(Math.min(...xs), Math.min(...ys), Math.max(...xs) - Math.min(...xs), Math.max(...ys) - Math.min(...ys));
      if (!out) out = r;
      else {
        const x0 = Math.min(out.x, r.x), y0 = Math.min(out.y, r.y);
        out = new DOMRect(x0, y0, Math.max(out.right, r.right) - x0, Math.max(out.bottom, r.bottom) - y0);
      }
    }
    return out;
  }
  function svgClientRect(el) {
    const b = svgBBox(el);
    const m = el.getScreenCTM ? el.getScreenCTM() : new DOMMatrix();
    const pts = [[b.x, b.y], [b.x + b.width, b.y], [b.x, b.y + b.height], [b.x + b.width, b.y + b.height]].map(([x, y]) => [m.a * x + m.c * y + m.e, m.b * x + m.d * y + m.f]);
    const xs = pts.map((p) => p[0]), ys = pts.map((p) => p[1]);
    return new DOMRect(Math.min(...xs), Math.min(...ys), Math.max(...xs) - Math.min(...xs), Math.max(...ys) - Math.min(...ys));
  }
  // HTML inside foreignObject: lines of shrink-to-fit text in the shared font,
  // wrapped at `max-width` when one is set.
  function foreignClientRect(el) {
    const size = fontSizeOf(el);
    const lh = cssNumber(el, "line-height");
    const lineHeight = isFinite(lh) ? (lh < 4 ? lh * size : lh) : size * 1.5;
    const maxWidth = cssNumber(el, "max-width");
    const lines = foreignLines(el, size, isFinite(maxWidth) ? maxWidth : Infinity);
    let width = 0;
    for (const l of lines) width = Math.max(width, l.width);
    let x = 0, y = 0;
    for (let p = el.parentElement; p; p = p.parentElement) {
      if (p.localName === "foreignObject") {
        const r = svgClientRect(p);
        x = r.left; y = r.top;
        break;
      }
    }
    return new DOMRect(x, y, width, lines.length * lineHeight);
  }
  function foreignLines(el, size, maxWidth) {
    const text = [];
    const walk = (n) => {
      for (const c of n.childNodes) {
        if (c.nodeType === 3) text.push(c.data);
        else if (c.nodeType === 1) {
          if (c.localName === "br") text.push("\n");
          else { walk(c); if (/^(div|p|li|tr)$/.test(c.localName)) text.push("\n"); }
        }
      }
    };
    walk(el);
    let host = el;
    while (host && !(host instanceof SVGElement)) host = host.parentElement;
    // HTML in a foreignObject: the font the surrounding SVG gives it.
    const font = host ? svgFont(host, size) : size + "px serif";
    const out = [];
    for (const raw of text.join("").split("\n")) {
      const words = raw.replace(/\s+/g, " ").trim();
      if (!words) continue;
      if (!isFinite(maxWidth)) { out.push({ text: words, width: H.measure(font, words)[0] }); continue; }
      let line = "";
      for (const w of words.split(" ")) {
        const next = line ? line + " " + w : w;
        if (line && H.measure(font, next)[0] > maxWidth) { out.push({ text: line, width: H.measure(font, line)[0] }); line = w; }
        else line = next;
      }
      if (line) out.push({ text: line, width: H.measure(font, line)[0] });
    }
    return out.length ? out : [{ text: "", width: 0 }];
  }
  return { measureSvgText, textWidth, svgTransform, pathLength, pointAtLength, svgBBox, svgClientRect, foreignClientRect };
})
