//! Disposable resident-shaped host for the glimpse-idle-memory script. No hooks, tray, mutex, or supervisor.

use super::*;

#[test]
#[ignore = "opens windows; run only through the glimpse-idle-memory script, on a spare desktop"]
fn disposable_host() {
    let out = PathBuf::from(env::var_os("GLIMPSE_MEASURE_OUT").expect("GLIMPSE_MEASURE_OUT"));
    assert!(out.is_absolute());
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
        windows::Win32::System::Ole::OleInitialize(None).unwrap();
    }
    let _queue = start_dispatcher().unwrap();
    let host = create_host().unwrap();
    let mut config = config::load();
    config.save_folder = out.join("shots").to_string_lossy().into_owned();
    config.recording_folder = out.join("recordings").to_string_lossy().into_owned();
    let mut app = new_app(host, config, None);
    fs::write(out.join("host.txt"), host.0.addr().to_string()).unwrap();
    run_loop(&mut app);
    let App { output, card, .. } = app;
    drop(card);
    output.finish();
    unsafe {
        let _ = DestroyWindow(host);
    }
}
