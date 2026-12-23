#![cfg_attr(not(target_os = "android"), allow(dead_code))]

slint::include_modules!();

mod bridge;
mod phone;

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    slint::android::init(app).expect("the Slint Android backend can be initialised");
    phone::run_ui();
}
