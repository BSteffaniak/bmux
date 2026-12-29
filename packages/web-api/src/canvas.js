// The 2D context of canvases, gradients, patterns and `Path2D` (see `canvas` in the prelude).
(function (H, env) {
  "use strict";
  const { ID, DOMException, DOMMatrix, HTMLCanvasElement, ImageData } = env;
  const INTERNAL = Symbol("internal");
  class CanvasGradient {
    constructor(canvas, kind, args) { this._canvas = canvas; this._kind = kind; this._args = args; this._offsets = []; this._colors = []; this._id = -1; }
    addColorStop(offset, color) {
      offset = +offset;
      if (!(offset >= 0 && offset <= 1)) throw new DOMException("offset out of range", "IndexSizeError");
      this._offsets.push(offset);
      this._colors.push(String(color));
      this._id = -1;
    }
    _register() {
      if (this._id < 0) this._id = H.canvasGradient(this._canvas[ID], this._kind, this._args, this._offsets, this._colors);
      return this._id;
    }
  }
  // A pattern holds its source (an image handle or a canvas) and matrix; it registers
  // with the drawing canvas when set as a style, as gradients do.
  class CanvasPattern {
    constructor(key, canvas, source, fromCanvas, repetition) {
      if (key !== INTERNAL) throw new TypeError("Illegal constructor");
      this._canvas = canvas; this._source = source; this._fromCanvas = fromCanvas;
      this._repetition = repetition; this._matrix = [1, 0, 0, 1, 0, 0]; this._id = -1;
    }
    setTransform(m) {
      const t = matrix2d(m);
      if (!t.every(isFinite)) return;
      this._matrix = t;
      this._id = -1;
    }
    _register(canvas) {
      if (this._id < 0 || this._on !== canvas) {
        this._on = canvas;
        this._id = H.canvasPattern(canvas[ID], this._source, this._fromCanvas, this._repetition, this._matrix);
      }
      return this._id;
    }
  }
  // A DOMMatrix2DInit as [a, b, c, d, e, f] (identity for undefined).
  function matrix2d(m) {
    if (m === undefined || m === null) return [1, 0, 0, 1, 0, 0];
    if (typeof m !== "object") throw new TypeError("the transform is not a DOMMatrix2DInit");
    const pick = (short, long, fallback) => Number(m[short] !== undefined ? m[short] : m[long] !== undefined ? m[long] : fallback);
    return [pick("a", "m11", 1), pick("b", "m12", 0), pick("c", "m21", 0), pick("d", "m22", 1), pick("e", "m41", 0), pick("f", "m42", 0)];
  }
  // The pixels of a CanvasImageSource for drawImage / createPattern: [handle, fromCanvas,
  // width, height], or null when it has no pixels yet.
  function imageSource(image) {
    if (image instanceof HTMLCanvasElement) {
      if (!image.getContext("2d")) return null;
      return [image[ID], true, image.width, image.height];
    }
    if (image && typeof image._decoded === "function") { const d = image._decoded(); return d ? [d[0], false, d[1], d[2]] : null; }
    if (image && image._bitmap) return [image._bitmap[0], false, image._bitmap[1], image._bitmap[2]];
    throw new TypeError("the image argument is not a CanvasImageSource");
  }

  const CTX_PROPS = {
    fillStyle: "#000000", strokeStyle: "#000000", lineWidth: 1, font: "10px sans-serif",
    textAlign: "start", textBaseline: "alphabetic", direction: "ltr", globalAlpha: 1,
    globalCompositeOperation: "source-over", lineCap: "butt", lineJoin: "miter", miterLimit: 10,
    lineDashOffset: 0, shadowBlur: 0, shadowColor: "rgba(0, 0, 0, 0)", shadowOffsetX: 0, shadowOffsetY: 0,
    imageSmoothingEnabled: true, imageSmoothingQuality: "low", filter: "none",
    letterSpacing: "0px", wordSpacing: "0px", fontKerning: "auto", textRendering: "auto",
  };
  class CanvasRenderingContext2D {
    constructor(canvas) {
      ctxProps();
      this.canvas = canvas;
      this._state = Object.assign({}, CTX_PROPS);
      this._stack = [];
      this._dash = [];
    }
    save() { this._stack.push([Object.assign({}, this._state), this._dash.slice()]); H.canvasCall(this.canvas[ID], "save", []); }
    restore() {
      const s = this._stack.pop();
      if (!s) return;
      this._state = s[0];
      this._dash = s[1];
      H.canvasCall(this.canvas[ID], "restore", []);
    }
    _clear() { this._state = Object.assign({}, CTX_PROPS); this._stack = []; this._dash = []; }
    reset() { this._clear(); H.canvasCall(this.canvas[ID], "reset", []); }
    setLineDash(segments) {
      const list = Array.from(segments || [], Number);
      if (list.some((x) => !isFinite(x) || x < 0)) return;
      this._dash = list.length % 2 ? list.concat(list) : list;
      H.canvasCall(this.canvas[ID], "setLineDash", this._dash);
    }
    getLineDash() { return this._dash.slice(); }
    createLinearGradient(x0, y0, x1, y1) { return new CanvasGradient(this.canvas, "linear", [x0, y0, x1, y1].map(Number)); }
    createRadialGradient(x0, y0, r0, x1, y1, r1) { return new CanvasGradient(this.canvas, "radial", [x0, y0, r0, x1, y1, r1].map(Number)); }
    createConicGradient(a, x, y) { return new CanvasGradient(this.canvas, "conic", [a, x, y].map(Number)); }
    createPattern(image, repetition) {
      const source = imageSource(image);
      repetition = repetition === null || repetition === undefined ? "" : String(repetition);
      if (repetition === "") repetition = "repeat";
      if (!["repeat", "repeat-x", "repeat-y", "no-repeat"].includes(repetition)) {
        throw new DOMException("'" + repetition + "' is not a valid repetition", "SyntaxError");
      }
      if (!source) return null;
      if (source[1] && (source[2] === 0 || source[3] === 0)) throw new DOMException("the canvas has no pixels", "InvalidStateError");
      const pattern = new CanvasPattern(INTERNAL, this.canvas, source[0], source[1], repetition);
      // The source's pixels as they are now.
      pattern._register(this.canvas);
      return pattern;
    }
    measureText(text) {
      // The canvas measures with the faces and settings it paints with.
      const c = H.canvasCall(this.canvas[ID], "measureText", [], String(text));
      if (c && c.length >= 12) {
        return {
          width: c[0], actualBoundingBoxLeft: c[1], actualBoundingBoxRight: c[2],
          actualBoundingBoxAscent: c[3], actualBoundingBoxDescent: c[4],
          fontBoundingBoxAscent: c[5], fontBoundingBoxDescent: c[6],
          emHeightAscent: c[7], emHeightDescent: c[8], hangingBaseline: c[9], alphabeticBaseline: c[10], ideographicBaseline: c[11],
        };
      }
      const m = H.measure(this._state.font, String(text));
      return {
        width: m[0], actualBoundingBoxLeft: 0, actualBoundingBoxRight: m[0],
        actualBoundingBoxAscent: m[1], actualBoundingBoxDescent: m[2],
        fontBoundingBoxAscent: m[3], fontBoundingBoxDescent: m[4],
        emHeightAscent: m[3], emHeightDescent: m[4], alphabeticBaseline: 0, hangingBaseline: m[3] * 0.8, ideographicBaseline: -m[4],
      };
    }
    fillText(text, x, y, maxWidth) { H.canvasCall(this.canvas[ID], "fillText", maxWidth === undefined ? [x, y] : [x, y, maxWidth], String(text)); }
    strokeText(text, x, y, maxWidth) { H.canvasCall(this.canvas[ID], "strokeText", maxWidth === undefined ? [x, y] : [x, y, maxWidth], String(text)); }
    drawImage(image, ...args) {
      let handle = -1, canvasSource = false, w = 0, h = 0;
      if (image instanceof HTMLCanvasElement) { handle = image[ID]; canvasSource = true; w = image.width; h = image.height; }
      else if (image && typeof image._decoded === "function") { const d = image._decoded(); if (!d) return; handle = d[0]; w = d[1]; h = d[2]; }
      else if (image && image._bitmap) { handle = image._bitmap[0]; w = image._bitmap[1]; h = image._bitmap[2]; }
      else return;
      let sx = 0, sy = 0, sw = w, sh = h, dx, dy, dw, dh;
      if (args.length === 2) { [dx, dy] = args; dw = w; dh = h; }
      else if (args.length === 4) { [dx, dy, dw, dh] = args; }
      else if (args.length === 8) { [sx, sy, sw, sh, dx, dy, dw, dh] = args; }
      else throw new TypeError("drawImage takes 3, 5 or 9 arguments");
      H.canvasDrawImage(this.canvas[ID], handle, canvasSource, [sx, sy, sw, sh, dx, dy, dw, dh].map(Number));
    }
    getImageData(x, y, w, h) {
      const data = H.getImageData(this.canvas[ID], x, y, w, h);
      return new ImageData(new Uint8ClampedArray(data), Math.max(0, w | 0), Math.max(0, h | 0));
    }
    putImageData(image, x, y) { H.putImageData(this.canvas[ID], Array.from(image.data), image.width, image.height, x, y); }
    createImageData(w, h) { if (typeof w === "object") { h = w.height; w = w.width; } return new ImageData(new Uint8ClampedArray(Math.max(0, w * h * 4)), w, h); }
    getContextAttributes() { return { alpha: true, desynchronized: false, colorSpace: "srgb", willReadFrequently: false }; }
    getTransform() { const t = H.canvasCall(this.canvas[ID], "getTransform", []) || [1, 0, 0, 1, 0, 0]; return new DOMMatrix(t); }
    setTransform(a, b, c, d, e, f) {
      if (typeof a === "object" && a !== null) { const m = a; a = m.a; b = m.b; c = m.c; d = m.d; e = m.e; f = m.f; }
      if (a === undefined) { H.canvasCall(this.canvas[ID], "resetTransform", []); return; }
      H.canvasCall(this.canvas[ID], "setTransform", [a, b, c, d, e, f]);
    }
    drawFocusIfNeeded() {}
  }
  // The state accessors, defined when the first context is made (startup stays cheap).
  let ctxPropsDefined = false;
  function ctxProps() {
    if (ctxPropsDefined) return;
    ctxPropsDefined = true;
    for (const name of Object.keys(CTX_PROPS)) defineCtxProp(name, CTX_PROPS[name]);
    ctxMethods();
  }
  function defineCtxProp(name, value) {
    Object.defineProperty(CanvasRenderingContext2D.prototype, name, {
      get() { return this._state[name]; },
      set(v) {
        if (typeof value === "number") {
          v = Number(v);
          if (!isFinite(v)) return;
          if ((name === "lineWidth" || name === "miterLimit") && v <= 0) return;
          if (name === "globalAlpha" && (v < 0 || v > 1)) return;
        }
        if (name === "fillStyle" || name === "strokeStyle") {
          if (v instanceof CanvasGradient) {
            this._state[name] = v;
            H.canvasSet(this.canvas[ID], name, "", v._register());
            return;
          }
          if (v instanceof CanvasPattern) {
            const id = v._register(this.canvas);
            if (id < 0) return;
            this._state[name] = v;
            H.canvasSet(this.canvas[ID], name, "", id);
            return;
          }
          v = String(v);
        }
        this._state[name] = v;
        H.canvasSet(this.canvas[ID], name, String(v), -1);
      },
    });
  }
  // The drawing methods, defined with the state accessors (`ctxProps`).
  function ctxMethods() {
  for (const m of ["fillRect", "strokeRect", "clearRect", "beginPath", "closePath", "moveTo", "lineTo", "arc", "arcTo", "ellipse", "rect", "roundRect", "bezierCurveTo", "quadraticCurveTo", "translate", "rotate", "scale", "transform", "resetTransform"]) {
    CanvasRenderingContext2D.prototype[m] = function (...args) {
      if (m === "roundRect") {
        const r = roundRectRadii(args[4]);
        if (!r) return;
        args = [args[0], args[1], args[2], args[3]].concat(r);
      }
      H.canvasCall(this.canvas[ID], m, args.map(Number));
    };
  }
  for (const m of ["fill", "stroke", "clip"]) {
    CanvasRenderingContext2D.prototype[m] = function (a, b) {
      if (a instanceof Path2D) {
        const rule = m === "stroke" ? 0 : fillRule(b);
        H.canvasCall(this.canvas[ID], m + "Path", [rule].concat(a._ops), a._strings.join("\0"));
        return;
      }
      H.canvasCall(this.canvas[ID], m, [m === "stroke" ? 0 : fillRule(a)]);
    };
  }
  }
  function fillRule(rule) {
    if (rule === undefined) return 0;
    rule = String(rule);
    if (rule !== "nonzero" && rule !== "evenodd") throw new TypeError("'" + rule + "' is not a valid CanvasFillRule");
    return rule === "evenodd" ? 1 : 0;
  }
  CanvasRenderingContext2D.prototype.isPointInPath = function (...args) {
    const path = args[0] instanceof Path2D ? args.shift() : null;
    const x = Number(args[0]), y = Number(args[1]), rule = fillRule(args[2]);
    if (!isFinite(x) || !isFinite(y)) return false;
    const r = path
      ? H.canvasCall(this.canvas[ID], "isPointInPath2d", [x, y, rule].concat(path._ops), path._strings.join("\0"))
      : H.canvasCall(this.canvas[ID], "isPointInPath", [x, y, rule]);
    return !!(r && r[0]);
  };
  CanvasRenderingContext2D.prototype.isPointInStroke = function (...args) {
    const path = args[0] instanceof Path2D ? args.shift() : null;
    const x = Number(args[0]), y = Number(args[1]);
    if (!isFinite(x) || !isFinite(y)) return false;
    const r = path
      ? H.canvasCall(this.canvas[ID], "isPointInStroke2d", [x, y, 0].concat(path._ops), path._strings.join("\0"))
      : H.canvasCall(this.canvas[ID], "isPointInStroke", [x, y]);
    return !!(r && r[0]);
  };
  // Path2D records, [code, argc, args...] each (see bmux_html's canvas `path_codes`).
  const PATH_CODE = { closePath: 0, moveTo: 1, lineTo: 2, quadraticCurveTo: 3, bezierCurveTo: 4, arcTo: 5, arc: 6, ellipse: 7, rect: 8, roundRect: 9 };
  const PATH_ARITY = { closePath: 0, moveTo: 2, lineTo: 2, quadraticCurveTo: 4, bezierCurveTo: 6, arcTo: 5, arc: 6, ellipse: 8, rect: 4 };
  const PATH_SVG = 10, PATH_BEGIN_ADD = 11, PATH_END_ADD = 12;
  // roundRect radii as [rx, ry] pairs, validated as the HTML Standard says.
  function roundRectRadii(radii) {
    if (radii === undefined) radii = 0;
    const list = typeof radii === "number" || (radii && typeof radii === "object" && radii.length === undefined) ? [radii] : Array.from(radii);
    if (list.length < 1 || list.length > 4) throw new RangeError("roundRect takes 1 to 4 radii");
    const out = [];
    for (const r of list) {
      const [x, y] = typeof r === "object" && r !== null ? [Number(r.x === undefined ? 0 : r.x), Number(r.y === undefined ? 0 : r.y)] : [Number(r), Number(r)];
      if (!isFinite(x) || !isFinite(y)) return null;
      if (x < 0 || y < 0) throw new RangeError("roundRect radii must not be negative");
      out.push(x, y);
    }
    return out;
  }
  class Path2D {
    constructor(path) {
      pathMethods();
      this._ops = [];
      this._strings = [];
      if (path instanceof Path2D) this.addPath(path);
      else if (path !== undefined) { this._ops.push(PATH_SVG, 1, 0); this._strings.push(String(path)); }
    }
    addPath(path, transform) {
      if (!(path instanceof Path2D)) throw new TypeError("addPath requires a Path2D");
      const m = matrix2d(transform);
      if (!m.every(isFinite)) return;
      const offset = this._strings.length;
      const ops = path._ops;
      this._ops.push(PATH_BEGIN_ADD, 6, ...m);
      for (let i = 0; i < ops.length; i += 2 + ops[i + 1]) {
        const record = ops.slice(i, i + 2 + ops[i + 1]);
        if (record[0] === PATH_SVG) record[2] += offset;
        this._ops.push(...record);
      }
      this._ops.push(PATH_END_ADD, 0);
      this._strings.push(...path._strings);
    }
    roundRect(x, y, w, h, radii) {
      const r = roundRectRadii(radii);
      const box = [x, y, w, h].map(Number);
      if (!r || !box.every(isFinite)) return;
      this._ops.push(PATH_CODE.roundRect, 4 + r.length, ...box, ...r);
    }
  }
  // Path2D's path methods, defined when the first path is made.
  let pathMethodsDefined = false;
  function pathMethods() {
  if (pathMethodsDefined) return;
  pathMethodsDefined = true;
  for (const m of Object.keys(PATH_ARITY)) {
    Path2D.prototype[m] = function (...args) {
      const values = args.slice(0, PATH_ARITY[m]).map(Number);
      while (values.length < PATH_ARITY[m]) values.push(m === "arc" || m === "ellipse" ? 0 : NaN);
      if ((m === "arc" && values[2] < 0) || (m === "ellipse" && (values[2] < 0 || values[3] < 0)) || (m === "arcTo" && values[4] < 0)) {
        throw new DOMException("the radius is negative", "IndexSizeError");
      }
      if (m === "arc") values[5] = args[5] ? 1 : 0;
      if (m === "ellipse") values[7] = args[7] ? 1 : 0;
      this._ops.push(PATH_CODE[m], values.length, ...values);
    };
  }
  }
  return { CanvasRenderingContext2D, CanvasGradient, CanvasPattern, Path2D };
})
