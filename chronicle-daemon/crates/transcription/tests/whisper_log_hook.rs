//! Runs whisper.cpp's own C code through the installed hook. Its own test
//! binary keeps the hook out of the crate's other tests. It must hold only
//! this one test, because `log::set_logger` succeeds once per process.

use std::sync::Mutex;

static LINES: Mutex<Vec<(log::Level, String, String)>> = Mutex::new(Vec::new());

struct Keep;

impl log::Log for Keep {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        LINES.lock().unwrap().push((
            record.level(),
            record.target().to_owned(),
            record.args().to_string(),
        ));
    }
    fn flush(&self) {}
}

static LOGGER: Keep = Keep;

#[test]
fn a_garbage_model_attaches_whisper_errors_and_keeps_display() {
    log::set_logger(&LOGGER).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    chronicle_transcription::install_log_hook();

    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().join(chronicle_transcription::MODELS_SUBDIR);
    std::fs::create_dir_all(&models).unwrap();
    std::fs::write(models.join("ggml-base.bin"), b"not a real ggml model").unwrap();
    let variant = chronicle_transcription::parse_variant("base").unwrap();

    let err = match chronicle_transcription::TranscriptionEngine::load(dir.path(), variant) {
        Ok(_) => panic!("a garbage model must not load"),
        Err(e) => e,
    };

    assert!(err.to_string().starts_with("model load failed: "), "{err}");
    assert!(!err.to_string().contains("bad magic"), "{err}");
    let attached = &err.whisper_lines().lines;
    assert!(
        attached
            .iter()
            .any(|l| l.level == log::Level::Error && l.text.contains("bad magic")),
        "{attached:#?}"
    );
    let logged = LINES.lock().unwrap();
    assert!(
        logged
            .iter()
            .any(|(level, target, _)| *level == log::Level::Info
                && target == chronicle_transcription::WHISPER_TARGET),
        "INFO lines go to the logger at once: {logged:#?}"
    );
    assert!(
        !logged
            .iter()
            .any(|(level, _, text)| *level == log::Level::Error && text.contains("bad magic")),
        "a failed call's ERROR lines are not logged directly: {logged:#?}"
    );
}
