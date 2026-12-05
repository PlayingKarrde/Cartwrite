//! Runs the Cartwrite app as an Android NativeActivity.
#![cfg(target_os = "android")]

use winit::platform::android::activity::AndroidApp;

/// Called by the NativeActivity glue when the activity starts.
#[no_mangle]
fn android_main(app: AndroidApp) {
    // stderr goes nowhere on Android, so send log messages and panics to logcat (`adb logcat -s cartwrite`).
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info).with_tag("cartwrite"),
    );
    std::panic::set_hook(Box::new(|info| log::error!("{info}")));

    // An app has no user cache folder for `dirs` to find, so keep downloads in the app's own data folder.
    if let Some(data) = app.internal_data_path() {
        cartwrite::cartwrite_core::titledb::set_cache_dir(data.join("cache"));
    }

    let options = cartwrite::eframe::NativeOptions {
        // eframe's docs call this a folder, but it is the settings file itself.
        persistence_path: app.internal_data_path().map(|d| d.join("app.ron")),
        android_app: Some(app),
        ..Default::default()
    };
    if let Err(e) = cartwrite::run(options) {
        log::error!("{e}");
    }
}
