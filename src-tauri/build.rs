const COMPILED_IN: [&str; 8] = [
    "FAYNOSYNC_URL",
    "FAYNOSYNC_EDGE_URL",
    "FAYNOSYNC_ACCOUNT",
    "FAYNOSYNC_APP_NAME",
    "FAYNOSYNC_CHANNEL",
    "FAYNOSYNC_TUF",
    "FAYNOSYNC_REPORT_KEY",
    "FAYNOSYNC_DOWNLOAD_TOKEN",
];

fn main() {
    for var in COMPILED_IN {
        println!("cargo:rerun-if-env-changed={var}");
    }
    // Release builds talk to faynoSync over https only; fail the build instead of shipping a
    // binary whose update checks are silently disabled.
    if std::env::var("PROFILE").as_deref() == Ok("release") {
        for var in ["FAYNOSYNC_URL", "FAYNOSYNC_EDGE_URL"] {
            if let Ok(v) = std::env::var(var) {
                if !v.is_empty() && !v.starts_with("https://") {
                    panic!("{var} must be an https:// URL in release builds");
                }
            }
        }
    }
    if let Ok(key) = std::env::var("FAYNOSYNC_REPORT_KEY") {
        let hex = key.strip_prefix("rpk_").unwrap_or("");
        if !key.is_empty() && !(hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())) {
            panic!("FAYNOSYNC_REPORT_KEY must be rpk_ followed by 64 hex characters");
        }
    }
    if let Ok(token) = std::env::var("FAYNOSYNC_DOWNLOAD_TOKEN") {
        let hex = token.strip_prefix("fnd_").unwrap_or("");
        if !token.is_empty() && !(hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())) {
            panic!("FAYNOSYNC_DOWNLOAD_TOKEN must be fnd_ followed by 64 hex characters");
        }
    }
    tauri_build::build()
}
