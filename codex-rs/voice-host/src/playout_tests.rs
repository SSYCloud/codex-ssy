use super::*;

fn init_audio_runtime() {
    gst::init().unwrap();
    let root = if codex_utils_cargo_bin::runfiles_available() {
        let resource = format!(
            "../../third_party/voice/native_link_{}_{}/runtime.json",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        Some(
            codex_utils_cargo_bin::find_resource!(resource)
                .unwrap()
                .parent()
                .unwrap()
                .to_path_buf(),
        )
    } else {
        std::env::var_os("CODEX_TEST_VOICE_RUNTIME").map(std::path::PathBuf::from)
    };
    // Ordinary Cargo builds use installed plugins; explicit fixtures must load exactly.
    if let Some(root) = root {
        for plugin in
            "app audioconvert audioresample coreelements opus rtp rtpmanager".split_whitespace()
        {
            let relative = if cfg!(target_os = "macos") {
                format!("plugins/libgst{plugin}.dylib")
            } else if cfg!(windows) {
                format!("bin/gst{plugin}.dll")
            } else {
                format!("lib/gstreamer-1.0/libgst{plugin}.so")
            };
            gst::Plugin::load_file(root.join(relative)).unwrap();
        }
    }
}
