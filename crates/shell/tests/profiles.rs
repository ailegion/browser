//! The build profiles stay what they are for: `release` is what users
//! get, `probe` is the same code with what a backtrace needs.

/// The `key = value` lines of `[name]` in the workspace's `Cargo.toml`.
fn profile(name: &str) -> Vec<(String, String)> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml");
    let text = std::fs::read_to_string(path).expect("the workspace's Cargo.toml");
    let header = format!("[{name}]");
    let lines: Vec<(String, String)> = text
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != header)
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.split('#').next().unwrap_or("").trim().to_owned()))
        .collect();
    assert!(!lines.is_empty(), "no [{name}] in Cargo.toml");
    lines
}

fn value<'a>(profile: &'a [(String, String)], key: &str) -> Option<&'a str> {
    profile.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

#[test]
fn release_has_no_debug_information() {
    let release = profile("profile.release");
    assert_eq!(value(&release, "debug"), Some("false"));
    assert_eq!(value(&release, "strip"), Some("true"));
    assert_eq!(value(&release, "opt-level"), Some("3"));
    // A panic in a tab is caught at its thread (plan D01).
    assert_eq!(value(&release, "panic"), Some("\"unwind\""));
    for key in ["debug-assertions", "overflow-checks", "incremental"] {
        assert!(matches!(value(&release, key), None | Some("false")), "{key} is on in release");
    }
}

/// A probe's timing speaks for release only while the two build the same
/// code: `probe` may change nothing but the debug information.
#[test]
fn probe_is_release_with_line_tables() {
    let probe = profile("profile.probe");
    assert_eq!(value(&probe, "inherits"), Some("\"release\""));
    assert_eq!(value(&probe, "debug"), Some("1"));
    assert_eq!(value(&probe, "strip"), Some("false"));
    assert_eq!(probe.len(), 3, "probe changes more than the debug information: {probe:?}");
}
