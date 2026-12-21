#![cfg(all(
    feature = "deep-plc-selftest",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

use std::sync::Mutex;

// Both replays exercise the process-wide receiver setting.
static TRIAL: Mutex<()> = Mutex::new(());

unsafe extern "C" {
    fn lk_deep_plc_selftest(input: *const i16, count: usize) -> i32;
}

fn replay(input: &[i16]) {
    let _guard = TRIAL.lock().unwrap();
    webrtc_sys::set_opus_deep_plc(false);
    // SAFETY: The synchronous C++ harness only reads this slice during the call.
    let status = unsafe { lk_deep_plc_selftest(input.as_ptr(), input.len()) };
    assert_eq!(status, 0, "failed checkpoint in deep_plc_selftest.cpp");
}

#[test]
fn neteq_loss_reset_dtx_and_fec() {
    let mut phase = 0.0_f32;
    let input: Vec<_> = (0..96_000)
        .map(|i| {
            let t = i as f32 / 48000.0;
            phase += std::f32::consts::TAU * (175.0 + 42.0 * (t * 12.0).sin()) / 48000.0;
            (9000.0 * phase.sin() + 2500.0 * (3.0 * phase).sin()) as i16
        })
        .collect();
    replay(&input);
}

#[test]
#[ignore = "set LK_PLC_TEST_PCM to a local 48 kHz mono s16le speech clip of at least 2 s"]
fn local_speech() {
    let bytes = std::fs::read(std::env::var_os("LK_PLC_TEST_PCM").unwrap()).unwrap();
    let input: Vec<_> = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    replay(&input);
}
