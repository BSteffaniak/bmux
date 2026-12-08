//! Declare the packaging cfg: links (`transport::link`) exist only outside a
//! dynamic plugin build (`--cfg bmux_plugin_dylib`).
fn main() {
    println!("cargo::rustc-check-cfg=cfg(bmux_plugin_dylib)");
}
