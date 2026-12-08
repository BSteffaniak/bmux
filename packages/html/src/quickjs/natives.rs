//! The `__host` natives the prelude builds the web platform on. Each one
//! calls the facade seams through [`SharedPage`](crate::seams::SharedPage);
//! none names a backend type.

use std::collections::BTreeMap;
use std::rc::Rc;

use rquickjs::{Ctx, Exception, Function, Object, Value};

use super::Shared;
use crate::models::{Activation, CellPoint, ConsoleLevel, NodeId, PixelSize, RasterImage};
use crate::seams::ScriptRequest;

/// A node id as a script number. Ids are below 2^53 for every backend.
#[allow(clippy::cast_precision_loss)]
#[must_use]
pub const fn number(node: NodeId) -> f64 {
    node.0 as f64
}

/// A script number as a node id.
#[must_use]
pub fn node(id: f64) -> Option<NodeId> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Checked to be a non-negative integer below 2^53 first.
    (id.is_finite() && id >= 0.0 && id.fract() == 0.0 && id < 9_007_199_254_740_992.0)
        .then_some(NodeId(id as u64))
}

fn ids(nodes: impl IntoIterator<Item = NodeId>) -> Vec<f64> {
    nodes.into_iter().map(number).collect()
}

/// A completion value as text.
#[must_use]
pub fn display(value: &Value<'_>) -> String {
    if let Some(text) = value.as_string() {
        return text.to_string().unwrap_or_default();
    }
    if value.is_undefined() {
        return "undefined".to_string();
    }
    if value.is_null() {
        return "null".to_string();
    }
    if let Some(flag) = value.as_bool() {
        return flag.to_string();
    }
    if let Some(number) = value.as_number() {
        return if number.fract() == 0.0 && number.abs() < 1e15 {
            format!("{number:.0}")
        } else {
            number.to_string()
        };
    }
    value
        .ctx()
        .json_stringify(value.clone())
        .ok()
        .flatten()
        .and_then(|text| text.to_string().ok())
        .unwrap_or_else(|| format!("{value:?}"))
}

/// The DOM `code` for a key value (best effort for US layouts).
#[must_use]
pub fn key_code(key: &str) -> String {
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if ch.is_ascii_alphabetic() => format!("Key{}", ch.to_ascii_uppercase()),
        (Some(ch), None) if ch.is_ascii_digit() => format!("Digit{ch}"),
        (Some(' '), None) => "Space".to_string(),
        (Some(_), None) => String::new(),
        _ => key.to_string(),
    }
}

/// Decoded images scripts load (by URL), with handles canvases draw from.
#[derive(Default)]
pub struct Images {
    by_url: BTreeMap<String, u32>,
    decoded: BTreeMap<u32, RasterImage>,
    bytes: usize,
    next: u32,
}

/// The most decoded image bytes a page keeps.
const MAX_IMAGE_BYTES: usize = 256 * 1024 * 1024;

impl Images {
    fn insert(&mut self, url: &str, image: RasterImage) -> u32 {
        let size = image.rgba.len();
        while self.bytes + size > MAX_IMAGE_BYTES {
            let Some((&oldest, _)) = self.decoded.iter().next() else {
                break;
            };
            if let Some(old) = self.decoded.remove(&oldest) {
                self.bytes -= old.rgba.len();
            }
            self.by_url.retain(|_, handle| *handle != oldest);
        }
        self.next += 1;
        let handle = self.next;
        self.bytes += size;
        self.decoded.insert(handle, image);
        self.by_url.insert(url.to_string(), handle);
        handle
    }

    /// A decoded image by handle.
    pub fn get(&self, handle: u32) -> Option<&RasterImage> {
        self.decoded.get(&handle)
    }
}

fn content_type(url: &str) -> &'static str {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    let extension = path.rsplit('.').next().unwrap_or("");
    match extension {
        "json" => "application/json",
        "js" | "mjs" => "text/javascript",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "csv" => "text/csv",
        "xml" => "application/xml",
        _ => "text/plain",
    }
}

fn url_parts(url: &url::Url) -> Vec<String> {
    let host = url.host_str().unwrap_or("").to_string();
    let port = url.port().map(|port| port.to_string()).unwrap_or_default();
    vec![
        url.to_string(),
        format!("{}:", url.scheme()),
        url.username().to_string(),
        url.password().unwrap_or("").to_string(),
        if port.is_empty() {
            host.clone()
        } else {
            format!("{host}:{port}")
        },
        host,
        port,
        url.path().to_string(),
        url.query().map(|q| format!("?{q}")).unwrap_or_default(),
        url.fragment().map(|f| format!("#{f}")).unwrap_or_default(),
        url.origin().ascii_serialization(),
    ]
}

fn decode_image(bytes: &[u8]) -> Option<RasterImage> {
    const MAX_SIDE: u32 = 16_384;
    const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;
    let raster = bmux_raster::decode(bytes, MAX_SIDE, MAX_SIDE, MAX_DECODED_BYTES).ok()?;
    Some(RasterImage {
        size: PixelSize::new(raster.width, raster.height),
        rgba: raster.rgba.into(),
    })
}

/// Install the natives as the `__host` global, which the prelude removes
/// after capturing it.
///
/// # Errors
///
/// * A function cannot be created.
#[allow(clippy::too_many_lines)]
// One table of natives keeps the binding surface reviewable in one place.
pub fn install<'js>(ctx: &Ctx<'js>, shared: &Rc<Shared>) -> rquickjs::Result<()> {
    let host = Object::new(ctx.clone())?;
    macro_rules! native {
        ($name:literal, $f:expr) => {{
            host.set($name, Function::new(ctx.clone(), $f)?)?;
        }};
    }
    let page = |s: &Rc<Shared>| Rc::clone(&s.page);

    // ---- tree ----
    let p = page(shared);
    native!("document", move || number(p.borrow().document()));
    let p = page(shared);
    native!("kind", move |id: f64| -> i32 {
        use crate::seams::NodeKind;
        match node(id).and_then(|n| p.borrow().kind(n)) {
            Some(NodeKind::Element) => 1,
            Some(NodeKind::Text) => 3,
            Some(NodeKind::Comment) => 8,
            Some(NodeKind::Document) => 9,
            Some(NodeKind::Other) => 0,
            None => -1,
        }
    });
    let p = page(shared);
    native!("tag", move |id: f64| node(id)
        .and_then(|n| p.borrow().tag_name(n)));
    let p = page(shared);
    native!("ns", move |id: f64| node(id)
        .and_then(|n| p.borrow().namespace(n)));
    let p = page(shared);
    native!("parent", move |id: f64| {
        node(id)
            .and_then(|n| p.borrow().parent(n))
            .map_or(-1.0, number)
    });
    let p = page(shared);
    native!("children", move |id: f64| {
        node(id)
            .map(|n| ids(p.borrow().children(n)))
            .unwrap_or_default()
    });
    let p = page(shared);
    native!("subtree", move |id: f64| {
        let page = p.borrow();
        let mut out = Vec::new();
        let mut stack: Vec<NodeId> = node(id).map(|n| page.children(n)).unwrap_or_default();
        while let Some(at) = stack.pop() {
            out.push(number(at));
            stack.extend(page.children(at));
        }
        out
    });
    let p = page(shared);
    native!("connected", move |id: f64| node(id)
        .is_some_and(|n| p.borrow().is_connected(n)));
    let p = page(shared);
    native!("create", move |tag: String| number(
        p.borrow_mut().create_element(&tag)
    ));
    let p = page(shared);
    native!("createNS", move |ns: String, tag: String| {
        number(p.borrow_mut().create_element_ns(&ns, &tag))
    });
    let p = page(shared);
    native!("createText", move |text: String| number(
        p.borrow_mut().create_text(&text)
    ));
    let p = page(shared);
    native!("createComment", move |text: String| {
        number(p.borrow_mut().create_comment(&text))
    });
    let p = page(shared);
    native!("insert", move |ctx: Ctx<'js>,
                            parent: f64,
                            child: f64,
                            before: f64| {
        let (Some(parent), Some(child)) = (node(parent), node(child)) else {
            return Err(Exception::throw_dom(&ctx, "NotFoundError", "no such node"));
        };
        p.borrow_mut()
            .insert_before(parent, child, node(before))
            .map_err(|e| Exception::throw_dom(&ctx, "NotFoundError", &e.message))
    });
    let p = page(shared);
    native!("remove", move |id: f64| {
        if let Some(n) = node(id) {
            let _ = p.borrow_mut().remove(n);
        }
    });
    let s = Rc::clone(shared);
    native!("release", move |id: f64| {
        if let Some(n) = node(id) {
            s.page.borrow_mut().release(n);
            let page = s.page.borrow();
            s.canvas_sizes
                .borrow_mut()
                .retain(|canvas, _| page.kind(*canvas).is_some());
            #[cfg(feature = "vello")]
            s.canvases
                .borrow_mut()
                .retain(|canvas, _| page.kind(*canvas).is_some());
        }
    });

    // ---- attributes and text ----
    let p = page(shared);
    native!("getAttr", move |id: f64, name: String| {
        node(id).and_then(|n| p.borrow().attribute(n, &name))
    });
    let p = page(shared);
    native!("setAttr", move |ctx: Ctx<'js>,
                             id: f64,
                             name: String,
                             value: String| {
        if name.is_empty() || name.contains(|c: char| c.is_whitespace() || "\"'>/=".contains(c)) {
            return Err(Exception::throw_dom(
                &ctx,
                "InvalidCharacterError",
                "invalid attribute name",
            ));
        }
        let Some(n) = node(id) else {
            return Ok(());
        };
        p.borrow_mut()
            .set_attribute(n, &name, &value)
            .map_err(|e| Exception::throw_dom(&ctx, "NotFoundError", &e.message))
    });
    let p = page(shared);
    native!("removeAttr", move |id: f64, name: String| {
        if let Some(n) = node(id) {
            let _ = p.borrow_mut().remove_attribute(n, &name);
        }
    });
    let p = page(shared);
    native!("attrNames", move |id: f64| {
        node(id)
            .map(|n| p.borrow().attribute_names(n))
            .unwrap_or_default()
    });
    let p = page(shared);
    native!("text", move |id: f64| {
        node(id)
            .map(|n| p.borrow().text_content(n))
            .unwrap_or_default()
    });
    let p = page(shared);
    native!("setText", move |id: f64, text: String| {
        if let Some(n) = node(id) {
            let _ = p.borrow_mut().set_text_content(n, &text);
        }
    });
    let p = page(shared);
    native!("setInner", move |ctx: Ctx<'js>, id: f64, html: String| {
        let Some(n) = node(id) else {
            return Ok(());
        };
        p.borrow_mut()
            .set_inner_html(n, &html)
            .map_err(|e| Exception::throw_dom(&ctx, "NotSupportedError", &e.message))
    });

    // ---- queries ----
    let p = page(shared);
    native!("byId", move |id: String| {
        p.borrow().element_by_id(&id).map_or(-1.0, number)
    });
    let p = page(shared);
    native!("qsa", move |ctx: Ctx<'js>, root: f64, selector: String| {
        let Some(root) = node(root) else {
            return Ok(Vec::new());
        };
        p.borrow()
            .query_selector_all_in(root, &selector)
            .map(ids)
            .map_err(|_| {
                Exception::throw_dom(
                    &ctx,
                    "SyntaxError",
                    &format!("'{selector}' is not a valid selector"),
                )
            })
    });
    let p = page(shared);
    native!("matches", move |ctx: Ctx<'js>,
                             id: f64,
                             selector: String| {
        let Some(n) = node(id) else {
            return Ok(false);
        };
        p.borrow().matches(n, &selector).map_err(|_| {
            Exception::throw_dom(
                &ctx,
                "SyntaxError",
                &format!("'{selector}' is not a valid selector"),
            )
        })
    });

    // ---- style and layout ----
    let s = Rc::clone(shared);
    native!("rect", move |id: f64| -> Option<Vec<f64>> {
        let n = node(id)?;
        let viewport = s.viewport.get();
        let mut page = s.page.borrow_mut();
        if !page.is_connected(n) {
            return None;
        }
        if page.needs_layout() {
            page.layout(viewport).ok()?;
            s.relaid.set(true);
        }
        let rect = page.node_rect(n)?;
        let (cw, ch) = (
            f64::from(viewport.cell_px.width),
            f64::from(viewport.cell_px.height),
        );
        Some(vec![
            f64::from(rect.col) * cw,
            f64::from(rect.row) * ch,
            f64::from(rect.width) * cw,
            f64::from(rect.height) * ch,
        ])
    });
    let s = Rc::clone(shared);
    native!("hitTest", move |col: f64, row: f64| -> f64 {
        if !(col.is_finite() && row.is_finite() && col >= 0.0 && row >= 0.0) {
            return -1.0;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Non-negative and finite; clamped to u32.
        let point = CellPoint::new(
            col.min(f64::from(u32::MAX)) as u32,
            row.min(f64::from(u32::MAX)) as u32,
        );
        s.page.borrow().hit_test(point).map_or(-1.0, number)
    });
    let p = page(shared);
    native!("computed", move |id: f64, property: String| {
        node(id).and_then(|n| p.borrow_mut().computed_property(n, &property))
    });
    let s = Rc::clone(shared);
    native!("viewport", move || -> Vec<f64> {
        let viewport = s.viewport.get();
        vec![
            f64::from(viewport.cols),
            f64::from(viewport.rows),
            f64::from(viewport.cell_px.width),
            f64::from(viewport.cell_px.height),
            if viewport.color_scheme == crate::models::ColorScheme::Dark {
                1.0
            } else {
                0.0
            },
        ]
    });

    // ---- window ----
    let s = Rc::clone(shared);
    native!("log", move |level: i32, text: String| {
        let level = match level {
            0 => ConsoleLevel::Debug,
            2 => ConsoleLevel::Warn,
            3 => ConsoleLevel::Error,
            _ => ConsoleLevel::Info,
        };
        s.log(level, text);
    });
    let s = Rc::clone(shared);
    native!("resolve", move |href: String| s.assets.resolve_href(&href));
    let s = Rc::clone(shared);
    native!("parseUrl", move |href: String,
                              base: Option<String>|
          -> Option<Vec<String>> {
        let parsed = match base {
            Some(base) => url::Url::parse(&base).ok()?.join(&href).ok()?,
            None => url::Url::parse(&href).ok()?,
        };
        let _ = &s;
        Some(url_parts(&parsed))
    });
    native!("setUrl", move |href: String,
                            part: String,
                            value: String|
          -> Option<Vec<String>> {
        let mut url = url::Url::parse(&href).ok()?;
        match part.as_str() {
            "protocol" => {
                let _ = url.set_scheme(value.trim_end_matches(':'));
            }
            "username" => {
                let _ = url.set_username(&value);
            }
            "password" => {
                let _ = url.set_password(Some(&value));
            }
            "host" => {
                let _ = url.set_host(Some(value.split(':').next().unwrap_or("")));
            }
            "hostname" => {
                let _ = url.set_host(Some(&value));
            }
            "port" => {
                let _ = url.set_port(value.parse().ok());
            }
            "pathname" => url.set_path(&value),
            "search" => {
                url.set_query(Some(value.trim_start_matches('?')).filter(|q| !q.is_empty()));
            }
            "hash" => {
                url.set_fragment(Some(value.trim_start_matches('#')).filter(|f| !f.is_empty()));
            }
            _ => {}
        }
        Some(url_parts(&url))
    });
    let s = Rc::clone(shared);
    native!("navigate", move |href: String| {
        s.activations.borrow_mut().push(Activation::Navigate {
            href: s.assets.resolve_href(&href),
        });
    });
    let s = Rc::clone(shared);
    native!("focus", move |id: f64| {
        s.requests.borrow_mut().push(ScriptRequest::Focus(node(id)));
    });
    let s = Rc::clone(shared);
    native!("activate", move |id: f64, toggled: bool| {
        if let Some(n) = node(id) {
            s.requests
                .borrow_mut()
                .push(ScriptRequest::Activate { node: n, toggled });
        }
    });
    let s = Rc::clone(shared);
    native!("submit", move |form: f64, submitter: f64| {
        if let Some(form) = node(form) {
            let activation =
                crate::controls::submission(&*s.page.borrow(), &s.assets, form, node(submitter));
            s.activations.borrow_mut().push(activation);
        }
    });
    let s = Rc::clone(shared);
    native!("bridges", move || -> Vec<Vec<String>> {
        s.hooks
            .bridges
            .iter()
            .map(|bridge| {
                std::iter::once(bridge.global.clone())
                    .chain(bridge.methods.iter().cloned())
                    .collect()
            })
            .collect()
    });
    let s = Rc::clone(shared);
    native!("bridge", move |global: String,
                            method: String,
                            payload: String|
          -> Option<String> {
        let bridge = s.hooks.bridges.iter().find(|b| b.global == global)?;
        s.activations.borrow_mut().push(Activation::HostMessage {
            bridge: global.clone(),
            method: method.clone(),
            payload: payload.clone(),
        });
        bridge
            .handler
            .as_ref()
            .and_then(|handler| handler.call(&global, &method, &payload))
    });
    let s = Rc::clone(shared);
    native!("runScript", move |ctx: Ctx<'js>, id: f64| -> bool {
        node(id).is_some_and(|n| super::run_script_element(&ctx, &s, n))
    });

    // ---- network (policy-gated by the asset loader) ----
    let s = Rc::clone(shared);
    native!("fetch", move |ctx: Ctx<'js>,
                           href: String|
          -> rquickjs::Result<Vec<String>> {
        let url = s.assets.resolve_href(&href);
        match s.assets.fetch(&url) {
            Ok(bytes) => Ok(vec![
                "200".to_string(),
                content_type(&url).to_string(),
                String::from_utf8_lossy(&bytes).into_owned(),
                url,
            ]),
            Err(error) => Err(Exception::throw_type(&ctx, &error.message)),
        }
    });
    let s = Rc::clone(shared);
    native!("loadImage", move |ctx: Ctx<'js>,
                               href: String|
          -> rquickjs::Result<Vec<f64>> {
        let url = s.assets.resolve_href(&href);
        if let Some(&handle) = s.images.borrow().by_url.get(&url)
            && let Some(image) = s.images.borrow().get(handle)
        {
            return Ok(vec![
                f64::from(handle),
                f64::from(image.size.width),
                f64::from(image.size.height),
            ]);
        }
        let bytes = s
            .assets
            .fetch(&url)
            .map_err(|error| Exception::throw_type(&ctx, &error.message))?;
        let image = decode_image(&bytes)
            .ok_or_else(|| Exception::throw_type(&ctx, "the image cannot be decoded"))?;
        let size = image.size;
        let handle = s.images.borrow_mut().insert(&url, image);
        Ok(vec![
            f64::from(handle),
            f64::from(size.width),
            f64::from(size.height),
        ])
    });

    // ---- storage ----
    let s = Rc::clone(shared);
    native!("storageGet", move |key: String| s
        .storage
        .borrow()
        .get(&key)
        .cloned());
    let s = Rc::clone(shared);
    native!("storageSet", move |key: String, value: String| -> bool {
        let mut storage = s.storage.borrow_mut();
        let used: usize = storage
            .iter()
            .filter(|(k, _)| **k != key)
            .map(|(k, v)| k.len() + v.len())
            .sum();
        if (used + key.len() + value.len()) as u64 > s.limits.storage_bytes {
            return false;
        }
        storage.insert(key, value);
        if let Some(hook) = &s.hooks.storage {
            hook.store(s.assets.base(), &storage);
        }
        true
    });
    let s = Rc::clone(shared);
    native!("storageRemove", move |key: String| {
        let mut storage = s.storage.borrow_mut();
        if storage.remove(&key).is_some()
            && let Some(hook) = &s.hooks.storage
        {
            hook.store(s.assets.base(), &storage);
        }
    });
    let s = Rc::clone(shared);
    native!("storageClear", move || {
        let mut storage = s.storage.borrow_mut();
        storage.clear();
        if let Some(hook) = &s.hooks.storage {
            hook.store(s.assets.base(), &storage);
        }
    });
    let s = Rc::clone(shared);
    native!("storageKeys", move || s
        .storage
        .borrow()
        .keys()
        .cloned()
        .collect::<Vec<_>>());

    // ---- text and canvas ----
    native!("measure", move |font: String, text: String| -> Vec<f64> {
        let size = crate::text_metrics::font_size(&font);
        let metrics = crate::text_metrics::measure(&text, size);
        let (width, ascent, descent) = (
            f64::from(metrics.width),
            f64::from(metrics.ascent),
            f64::from(metrics.descent),
        );
        vec![width, ascent, descent, ascent, descent]
    });
    install_canvas(ctx, &host, shared)?;

    ctx.globals().set("__host", host)?;
    Ok(())
}

#[cfg(feature = "vello")]
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
// One table of canvas natives; `x`, `y`, `w`, `h` mirror the Canvas API.
fn install_canvas<'js>(
    ctx: &Ctx<'js>,
    host: &Object<'js>,
    shared: &Rc<Shared>,
) -> rquickjs::Result<()> {
    use crate::canvas::{Canvas2d, StyleValue};

    let max_pixels = shared.limits.island_max_px.saturating_mul(4);
    let s = Rc::clone(shared);
    host.set(
        "canvasResize",
        Function::new(
            ctx.clone(),
            move |id: f64, width: f64, height: f64, reset: bool| {
                let Some(n) = node(id) else {
                    return;
                };
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // Clamped to u32 first.
                let size = PixelSize::new(
                    width.clamp(0.0, f64::from(u32::MAX)) as u32,
                    height.clamp(0.0, f64::from(u32::MAX)) as u32,
                );
                let mut canvases = s.canvases.borrow_mut();
                let same = canvases.get(&n).is_some_and(|canvas| canvas.size() == size);
                if reset || !same {
                    let canvas = Canvas2d::new(size, max_pixels);
                    if canvas.size() != size {
                        s.log(
                            ConsoleLevel::Warn,
                            format!(
                                "a {}x{} canvas exceeds the page's pixel bound; it stays empty",
                                size.width, size.height
                            ),
                        );
                    }
                    canvases.insert(n, canvas);
                }
                s.canvas_sizes.borrow_mut().insert(n, size);
            },
        )?,
    )?;
    let s = Rc::clone(shared);
    host.set(
        "canvasCall",
        Function::new(
            ctx.clone(),
            move |id: f64,
                  method: String,
                  args: Vec<f64>,
                  text: rquickjs::function::Opt<String>| {
                let n = node(id)?;
                let mut canvases = s.canvases.borrow_mut();
                let canvas = canvases.get_mut(&n)?;
                canvas.call(&method, &args, text.0.as_deref())
            },
        )?,
    )?;
    let s = Rc::clone(shared);
    host.set(
        "canvasSet",
        Function::new(
            ctx.clone(),
            move |id: f64, property: String, value: String, gradient: f64| {
                let Some(n) = node(id) else {
                    return;
                };
                if let Some(canvas) = s.canvases.borrow_mut().get_mut(&n) {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    // A gradient index returned by `canvasGradient`.
                    let value = if gradient >= 0.0 {
                        StyleValue::Gradient(gradient as usize)
                    } else {
                        StyleValue::Text(&value)
                    };
                    canvas.set(&property, value);
                }
            },
        )?,
    )?;
    let s = Rc::clone(shared);
    host.set(
        "canvasGradient",
        Function::new(
            ctx.clone(),
            move |id: f64,
                  kind: String,
                  args: Vec<f64>,
                  offsets: Vec<f64>,
                  colors: Vec<String>|
                  -> f64 {
                let Some(n) = node(id) else {
                    return -1.0;
                };
                let stops: Vec<(f64, &str)> = offsets
                    .iter()
                    .copied()
                    .zip(colors.iter().map(String::as_str))
                    .collect();
                s.canvases.borrow_mut().get_mut(&n).map_or(-1.0, |canvas| {
                    #[allow(clippy::cast_precision_loss)]
                    // Gradient indexes are bounded (see `create_gradient`).
                    let index = canvas.create_gradient(&kind, &args, &stops) as f64;
                    index
                })
            },
        )?,
    )?;
    let s = Rc::clone(shared);
    host.set(
        "canvasDrawImage",
        Function::new(
            ctx.clone(),
            move |id: f64, source: f64, from_canvas: bool, rect: Vec<f64>| {
                let (Some(n), Ok(rect)) = (node(id), <[f64; 8]>::try_from(rect)) else {
                    return;
                };
                let image = if from_canvas {
                    node(source).and_then(|source| {
                        s.canvases
                            .borrow_mut()
                            .get_mut(&source)
                            .and_then(|canvas| canvas.image().ok())
                    })
                } else {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    // Image handles are small positive integers.
                    let handle = source.clamp(0.0, f64::from(u32::MAX)) as u32;
                    s.images.borrow().get(handle).cloned()
                };
                if let (Some(image), Some(canvas)) = (image, s.canvases.borrow_mut().get_mut(&n)) {
                    canvas.draw_image(&image, rect);
                }
            },
        )?,
    )?;
    let s = Rc::clone(shared);
    host.set(
        "getImageData",
        Function::new(
            ctx.clone(),
            move |id: f64, x: f64, y: f64, w: f64, h: f64| -> Vec<u8> {
                let Some(n) = node(id) else {
                    return Vec::new();
                };
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // Clamped to the canvas bound first.
                let (x, y, w, h) = (
                    x.clamp(-1e9, 1e9) as i64,
                    y.clamp(-1e9, 1e9) as i64,
                    w.clamp(0.0, 65_535.0) as u32,
                    h.clamp(0.0, 65_535.0) as u32,
                );
                if u64::from(w) * u64::from(h) > max_pixels {
                    return Vec::new();
                }
                s.canvases
                    .borrow_mut()
                    .get_mut(&n)
                    .map(|canvas| canvas.read(x, y, w, h))
                    .unwrap_or_default()
            },
        )?,
    )?;
    let s = Rc::clone(shared);
    host.set(
        "putImageData",
        Function::new(
            ctx.clone(),
            move |id: f64, data: Vec<u8>, w: f64, h: f64, x: f64, y: f64| {
                let Some(n) = node(id) else {
                    return;
                };
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // Clamped first.
                let (w, h, x, y) = (
                    w.clamp(0.0, 65_535.0) as u32,
                    h.clamp(0.0, 65_535.0) as u32,
                    x.clamp(-1e9, 1e9) as i64,
                    y.clamp(-1e9, 1e9) as i64,
                );
                if let Some(canvas) = s.canvases.borrow_mut().get_mut(&n) {
                    canvas.write(&data, w, h, x, y);
                }
            },
        )?,
    )?;
    Ok(())
}

/// Without a canvas rasterizer, canvases record their size but draw nothing.
#[cfg(not(feature = "vello"))]
fn install_canvas<'js>(
    ctx: &Ctx<'js>,
    host: &Object<'js>,
    shared: &Rc<Shared>,
) -> rquickjs::Result<()> {
    let s = Rc::clone(shared);
    host.set(
        "canvasResize",
        Function::new(
            ctx.clone(),
            move |id: f64, width: f64, height: f64, _reset: bool| {
                if let Some(n) = node(id) {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    // Clamped to u32 first.
                    let size = PixelSize::new(
                        width.clamp(0.0, f64::from(u32::MAX)) as u32,
                        height.clamp(0.0, f64::from(u32::MAX)) as u32,
                    );
                    s.canvas_sizes.borrow_mut().insert(n, size);
                }
            },
        )?,
    )?;
    let ignore =
        |name: &str| -> rquickjs::Result<()> { host.set(name, Function::new(ctx.clone(), || {})?) };
    ignore("canvasCall")?;
    ignore("canvasSet")?;
    ignore("canvasDrawImage")?;
    ignore("putImageData")?;
    host.set("canvasGradient", Function::new(ctx.clone(), || -1.0)?)?;
    host.set("getImageData", Function::new(ctx.clone(), Vec::<u8>::new)?)?;
    Ok(())
}
