//! Renders the launcher icon into `$OUT_DIR/res/mipmap-*/ic_launcher.png`, where packaging/build-android.py picks it
//! up for the APK.

#[path = "../cartwrite/src/icon.rs"]
#[allow(dead_code)]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=../cartwrite/src/icon.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }
    let res = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("res");
    for (density, size) in [("mdpi", 48), ("hdpi", 72), ("xhdpi", 96), ("xxhdpi", 144), ("xxxhdpi", 192)] {
        let dir = res.join(format!("mipmap-{density}"));
        std::fs::create_dir_all(&dir).expect("create icon folder");
        let rgba = icon::render(size, icon::ICON_RED);
        image::save_buffer(dir.join("ic_launcher.png"), &rgba, size, size, image::ExtendedColorType::Rgba8)
            .expect("write icon");
    }
}
