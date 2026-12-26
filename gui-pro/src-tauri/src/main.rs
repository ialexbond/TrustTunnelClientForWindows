#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // G-03.1-10: this executable doubles as the one-shot helper that delivers a Ctrl+C to the VPN
    // core's console (`console_ctrl.rs`: `<exe> --tt-send-ctrl-c <pid>`). It must finish before
    // anything else runs; every normal launch gets `None` and continues untouched.
    if let Some(code) = trusttunnel_lib::ctrl_c_helper_exit_code() {
        std::process::exit(code);
    }

    // D-09: the installer's one-shot helpers (stop the app, erase the secrets of 38-15, give the
    // hotspot back) run before Tauri and WebView2 start, inside the installed executable, so the
    // installer can do what NSIS cannot, such as check a process image path.
    if let Some(code) = trusttunnel_lib::install_helper_exit_code() {
        std::process::exit(code);
    }

    // The environment comes from the signed-in user, the rights are those of an administrator.
    trusttunnel_lib::settle_own_process();

    // The WebView2 profile is the application's ENTIRE browser-side storage: feature toggles,
    // failover exclusions, language, theme, tab memory. Nothing in the milestone review named it,
    // and that is exactly why it is dangerous — its failure mode is not an error dialog but
    // AMNESIA, the app quietly forgetting every setting the user ever chose.
    //
    // The work is delegated to the library so the resolution rule lives in ONE place
    // (`ssh::user_data_dir`) instead of being re-derived here from `current_exe()` — which is
    // what keeps the profile in step with the rest of the data if the root ever moves. It must
    // run BEFORE Tauri/WebView2 initializes — WebView2 reads the variable once, at startup, and
    // locks the directory — which is the whole reason this sits in `main()` and not in `.setup()`.
    trusttunnel_lib::init_data_root_early();

    trusttunnel_lib::run()
}
