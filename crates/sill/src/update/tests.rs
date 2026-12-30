use super::*;

fn release(tag: &str, prerelease: bool, draft: bool) -> Value {
    serde_json::json!({
        "tag_name": tag,
        "html_url": format!("https://github.com/{RELEASES_REPO}/releases/tag/{tag}"),
        "prerelease": prerelease,
        "draft": draft,
    })
}

fn body(releases: &[Value]) -> Vec<u8> {
    serde_json::to_vec(releases).unwrap()
}

#[test]
fn versions_order_as_semver_says() {
    let order = [
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
        "1.0.1",
        "1.1.0",
        "2.0.0",
    ];
    for pair in order.windows(2) {
        let (a, b) = (
            Version::parse(pair[0]).unwrap(),
            Version::parse(pair[1]).unwrap(),
        );
        assert!(a < b, "{} < {}", pair[0], pair[1]);
    }
    assert_eq!(Version::parse("v1.2.3+build.5"), Version::parse("1.2.3"));
    for bad in [
        "bundles-2026-11-16",
        "1.2",
        "1.2.3.4",
        "1.2.x",
        "1.0.0-",
        "1.0.0-beta..1",
        "",
    ] {
        assert_eq!(Version::parse(bad), None, "{bad}");
    }
    assert!(Version::parse(SUITE_VERSION).is_some());
}

#[test]
fn newest_skips_drafts_bundles_and_older_releases() {
    let reply = body(&[
        release("bundles-2026-11-16", true, false),
        release("v1.0.0-beta.3", true, true),
        release("v1.0.0-beta.2", true, false),
        release("v1.0.0-beta.1", true, false),
        release("v0.9.0", false, false),
    ]);
    let found = newest(&reply, "1.0.0-beta.1").unwrap();
    assert_eq!(found.version, "1.0.0-beta.2");
    assert!(found.url.ends_with("/releases/tag/v1.0.0-beta.2"));
    assert_eq!(newest(&reply, "1.0.0-beta.2"), None);
}

#[test]
fn a_stable_install_is_not_offered_prereleases() {
    let reply = body(&[
        release("v1.1.0-beta.1", true, false),
        release("v1.0.1", false, false),
    ]);
    assert_eq!(newest(&reply, "1.0.0").unwrap().version, "1.0.1");
    assert_eq!(
        newest(&reply, "1.0.0-beta.1").unwrap().version,
        "1.1.0-beta.1"
    );
    assert_eq!(
        newest(&body(&[release("v1.1.0-beta.1", true, false)]), "1.0.1"),
        None
    );
}

#[test]
fn newest_refuses_odd_replies() {
    assert_eq!(newest(b"not json", SUITE_VERSION), None);
    assert_eq!(newest(b"{\"message\": \"Not Found\"}", SUITE_VERSION), None);
    let mut elsewhere = release("v9.0.0", false, false);
    elsewhere["html_url"] = "https://example.com/evil".into();
    assert_eq!(newest(&body(&[elsewhere]), SUITE_VERSION), None);
}

#[test]
fn a_check_is_due_a_day_after_the_last() {
    let day = CHECK_EVERY.as_secs();
    let state = State {
        last_check: 1_000_000,
        notified: String::new(),
    };
    assert!(!due(&state, 1_000_000 + day - 1));
    assert!(due(&state, 1_000_000 + day));
    assert!(due(&state, 999_999), "a clock set back checks at once");
    assert!(due(&State::default(), 1));
}

#[test]
fn the_switch_is_on_unless_exactly_false() {
    assert!(enabled_in("{}"));
    assert!(enabled_in("not json"));
    assert!(enabled_in(r#"{"checkForUpdates": "false"}"#));
    assert!(enabled_in(r#"{"checkForUpdates": true}"#));
    assert!(!enabled_in(r#"{"checkForUpdates": false}"#));
    assert!(enabled(None));
}

#[test]
fn turning_the_switch_keeps_the_rest_of_the_file() {
    let original = "{\n    \"hotkey\": \"Win+F\",\n    \"preferredFolders\": [\"dev\"]\n}\n";
    let off = with_setting(original, false).unwrap();
    assert!(!enabled_in(&off));
    assert!(
        off.contains("    \"hotkey\": \"Win+F\",\n    \"preferredFolders\": [\"dev\"]\n}\n"),
        "{off}"
    );
    let on = with_setting(&off, true).unwrap();
    assert!(enabled_in(&on));
    assert_eq!(on.replace("\n  \"checkForUpdates\": true,", ""), original);
    assert_eq!(
        with_setting("{}", false).unwrap().trim(),
        "{\n  \"checkForUpdates\": false}"
    );
    assert!(!enabled_in(&with_setting("", false).unwrap()));
    assert!(with_setting("[1, 2]", false).is_err());
    assert!(with_setting("{ broken", false).is_err());
}

#[test]
fn set_enabled_writes_a_file_the_switch_reads() {
    let folder = std::env::temp_dir().join(format!("sill-update-test-{}", std::process::id()));
    let path = folder.join("settings.json");
    set_enabled(&path, false).unwrap();
    assert!(!enabled(Some(&path)));
    set_enabled(&path, true).unwrap();
    assert!(enabled(Some(&path)));
    fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn the_balloon_names_the_version() {
    let release = Release {
        version: "1.0.1".into(),
        url: String::new(),
    };
    assert_eq!(
        notice::text(&release),
        "windowsill 1.0.1 is available. Click to open its release page."
    );
}

fn scratch(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("sill-update-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    folder
}

#[test]
fn state_round_trips_and_leaves_no_temp_file() {
    let folder = scratch("roundtrip");
    let path = folder.join("update-check.json");
    let state = State {
        last_check: 7,
        notified: "1.0.1".into(),
    };
    write_state(&path, &state).unwrap();
    write_state(&path, &state).unwrap();
    assert_eq!(read_state(&path), state);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    let _ = fs::remove_dir_all(&folder);
}

#[test]
fn an_oversized_state_file_reads_as_absent() {
    let folder = scratch("oversized");
    let path = folder.join("update-check.json");
    let padding = " ".repeat(MAX_STATE_BYTES as usize);
    fs::write(&path, format!("{{\"lastCheck\": 5{padding}}}")).unwrap();
    assert_eq!(read_state(&path), State::default());
    let _ = fs::remove_dir_all(&folder);
}

#[test]
fn a_linked_state_file_or_folder_is_refused() {
    let folder = scratch("linked");
    let target = folder.join("target.txt");
    fs::write(&target, "keep").unwrap();
    let link = folder.join("update-check.json");
    // Creating a symlink needs Developer Mode or elevation; without it there is nothing to refuse.
    if std::os::windows::fs::symlink_file(&target, &link).is_ok() {
        assert!(write_state(&link, &State::default()).is_err());
        assert_eq!(read_state(&link), State::default());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    }
    let _ = fs::remove_dir_all(&folder);
}
