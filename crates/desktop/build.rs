fn main() {
    println!("cargo:rerun-if-changed=ui/settings_window.slint");
    slint_build::compile("ui/app.slint").unwrap();
}
