use super::*;

fn resolve(toml: &str) -> AppResult<ClassifierConfig> {
    let raw: RawConfig = toml::from_str(toml).unwrap();
    resolve_classifier(&raw.classifier, &|_| None)
}

#[test]
fn decision_absent_and_disabled_preserve_default_pipeline() {
    assert!(resolve("").unwrap().decision.is_none());
    let config = resolve("[classifier.decision]\nenabled = false").unwrap();
    assert!(!config.decision.unwrap().enabled);
}

#[test]
fn decision_defaults_and_prompt_override_are_configurable() {
    let config = resolve(
        r#"
[classifier.decision]
enabled = true
endpoint = "http://localhost:5555/v1/systemone"
model = "local-fauna"
"#,
    )
    .unwrap()
    .decision
    .unwrap();
    assert_eq!(
        config.endpoint.as_str(),
        "http://localhost:5555/v1/systemone"
    );
    assert_eq!(config.model, "local-fauna");
    assert_eq!(config.threshold, 0.6);
    assert_eq!(config.request_timeout_seconds, 30);
    assert_eq!(config.prompt, crate::decision::FAUNA_PROMPT);
    let config = resolve(
        r#"
[classifier.decision]
enabled = true
model = "another-model"
threshold = 0.75
request_timeout_seconds = 5
prompt = "Does the image show a real animal?"
"#,
    )
    .unwrap()
    .decision
    .unwrap();
    assert_eq!(config.threshold, 0.75);
    assert_eq!(config.request_timeout_seconds, 5);
    assert_eq!(config.prompt, "Does the image show a real animal?");
}

#[test]
fn decision_rejects_invalid_settings_before_any_requests() {
    let cases = [
        "threshold = -0.1",
        "threshold = 1.1",
        "threshold = nan",
        "threshold = inf",
        "request_timeout_seconds = 0",
        "prompt = ''",
        "endpoint = 'file:///tmp/model'",
        "endpoint = 'http://user:secret@localhost/v1/systemone'",
        "endpoint = 'http://localhost/v1/systemone?secret=abc'",
        "endpoint = 'http://localhost/v1/systemone#fragment'",
    ];
    for case in cases {
        let input = format!("[classifier.decision]\nenabled = true\nmodel = 'local'\n{case}\n");
        assert!(resolve(&input).is_err(), "accepted {case}");
    }
    assert!(resolve("[classifier.decision]\nenabled = true\n").is_err());
    let unknown = "[classifier.decision]\nenabled = true\nmodel = 'local'\nprobablity = 0.6";
    assert!(toml::from_str::<RawConfig>(unknown).is_err());
    for boundary in [0.0, 1.0] {
        assert!(
            resolve(&format!(
                "[classifier.decision]\nenabled = true\nmodel = 'local'\nthreshold = {boundary:?}"
            ))
            .is_ok()
        );
    }
}
