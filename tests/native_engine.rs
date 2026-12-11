//! Opt-in private graph integration test. Never attach to the desktop server.
use micstudio::engine::pipewire_engine::run_engine;
use micstudio::ipc::{IpcRequest, IpcResponse, send_command, socket_path};
use micstudio::presets::PresetManager;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

#[test]
#[ignore = "run with scripts/test-native-engine.py in an isolated synthetic PipeWire graph"]
fn native_engine_acknowledges_and_processes_audio() {
    assert_eq!(
        std::env::var("PIPEWIRE_REMOTE").as_deref(),
        Ok("micstudio-native-test")
    );
    assert_eq!(
        std::env::var("XDG_RUNTIME_DIR"),
        std::env::var("PIPEWIRE_RUNTIME_DIR")
    );
    let mgr = PresetManager::new().unwrap();
    let initial = mgr.find_preset("Natural Clean").unwrap();
    let deep = mgr.find_preset("Deep Voice").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    struct StopGuard(Arc<AtomicBool>);
    impl Drop for StopGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let _guard = StopGuard(stop.clone());
    let worker_stop = stop.clone();
    let worker = std::thread::spawn(move || run_engine(initial, worker_stop));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket_path().exists() {
        assert!(Instant::now() < deadline, "native engine socket missing");
        assert!(!worker.is_finished(), "native engine exited during startup");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(matches!(
        send_command(&IpcRequest::ApplyPreset(deep)).unwrap(),
        IpcResponse::Success
    ));
    assert!(
        matches!(send_command(&IpcRequest::GetStatus).unwrap(), IpcResponse::Status {active_preset, ..} if active_preset == "Deep Voice")
    );
    // A second engine must not unlink or replace the first engine socket.
    assert!(
        run_engine(
            mgr.find_preset("Natural Clean").unwrap(),
            Arc::new(AtomicBool::new(false))
        )
        .is_err()
    );
    assert!(matches!(
        send_command(&IpcRequest::ApplyPreset(
            mgr.find_preset("Natural Clean").unwrap()
        ))
        .unwrap(),
        IpcResponse::Success
    ));
    assert!(
        matches!(send_command(&IpcRequest::GetStatus).unwrap(), IpcResponse::Status {active_preset, ..} if active_preset == "Natural Clean")
    );
    println!("IPC acknowledgements and duplicate socket protection passed");
    let mut recorder = std::process::Command::new("pw-record")
        .args([
            "--target",
            "ghelper-audio",
            "--rate",
            "48000",
            "--channels",
            "1",
            "--format",
            "s16",
        ])
        .arg(std::env::var("MICSTUDIO_TEST_RECORDING").unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut peak = 0.0f32;
    while Instant::now() < deadline {
        if let IpcResponse::Status { telemetry, .. } = send_command(&IpcRequest::GetStatus).unwrap()
        {
            peak = peak.max(telemetry.peak_level);
            if peak > 0.0001 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(500));
    let _ = std::process::Command::new("kill")
        .args(["-INT", &recorder.id().to_string()])
        .status();
    let _ = recorder.wait();
    assert!(matches!(
        send_command(&IpcRequest::StopEngine).unwrap(),
        IpcResponse::Success
    ));
    worker.join().unwrap().unwrap();
    assert!(!socket_path().exists(), "socket leaked");
    assert!(peak > 0.0001, "no synthetic signal through native engine");
    println!("Native engine processed synthetic audio (peak {peak:.6}); IPC stopped cleanly");
}
