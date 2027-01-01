use super::*;
use std::sync::mpsc;

#[test]
fn newer_probe_replaces_the_one_waiting_behind_a_running_probe() {
    let queue = Arc::new(ProbeQueue::default());
    let ran = Arc::new(Mutex::new(Vec::new()));
    let workers = Arc::new(AtomicUsize::new(0));
    let (started_tx, started) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let spawn = |task: ProbeTask| {
        workers.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(task);
        Ok::<(), ()>(())
    };
    let record = |name: &'static str| -> ProbeTask {
        let ran = ran.clone();
        Box::new(move || ran.lock().unwrap().push(name))
    };

    // The first probe blocks inside the worker, so later ones have to wait.
    let first: ProbeTask = {
        let ran = ran.clone();
        Box::new(move || {
            started_tx.send(()).unwrap();
            gate.recv().unwrap();
            ran.lock().unwrap().push("first");
        })
    };
    queue.submit(first, spawn).unwrap();
    started.recv().unwrap();
    queue.submit(record("second"), spawn).unwrap();
    queue.submit(record("third"), spawn).unwrap();
    release.send(()).unwrap();
    while queue.state.lock().unwrap().worker_running {
        std::thread::yield_now();
    }

    assert_eq!(*ran.lock().unwrap(), ["first", "third"]);
    assert_eq!(workers.load(Ordering::SeqCst), 1);
    // With the worker finished, the next probe starts a new one.
    queue.submit(record("fourth"), spawn).unwrap();
    while queue.state.lock().unwrap().worker_running {
        std::thread::yield_now();
    }
    assert_eq!(ran.lock().unwrap().last(), Some(&"fourth"));
    assert_eq!(workers.load(Ordering::SeqCst), 2);
}

#[test]
fn failed_worker_start_leaves_the_queue_ready() {
    let queue = Arc::new(ProbeQueue::default());
    assert!(queue.submit(Box::new(|| {}), |_| Err("no thread")).is_err());
    let mut started = false;
    queue
        .submit(Box::new(|| {}), |_| {
            started = true;
            Ok::<(), ()>(())
        })
        .unwrap();
    assert!(started);
}

#[test]
fn shell_clsids_match_manifest_and_installer_registers_that_manifest() {
    const MANIFEST: &str = include_str!("../../pkg/AppxManifest.xml");
    const INSTALLER: &str = include_str!("../../scripts/install.ps1");
    let convert = format!("{:?}", CONVERT_CLSID).to_ascii_lowercase();

    assert!(MANIFEST.contains(&format!("<com:Class Id=\"{convert}\"")));
    assert!(MANIFEST.contains(&format!("<desktop5:Verb Id=\"Flip\" Clsid=\"{convert}\"")));
    // A second verb would make Windows group them under its own "Flip" level (design.md).
    assert_eq!(MANIFEST.matches("<desktop5:Verb ").count(), 1);
    // Installation stages this manifest, signs it into a package, and registers that package instead of carrying
    // a second class-ID inventory in PowerShell.
    assert!(INSTALLER.contains("'pkg\\AppxManifest.xml'"));
    assert!(INSTALLER.contains("Add-AppxPackage -Path $signedPackage"));
}

#[test]
fn pending_commands_enable_and_completed_unavailable_commands_hide() {
    let available = Availability {
        targets: vec![Format::Png],
        ..Default::default()
    };
    for action in [
        Action::Menu,
        Action::Undo,
        Action::Convert(Format::Png),
        Action::Smaller,
        Action::StripInfo,
        Action::RemoveAudio,
    ] {
        assert_eq!(command_state(action, None), ECS_ENABLED.0 as u32);
        assert_eq!(
            command_state(action, Some(&Availability::default())),
            ECS_HIDDEN.0 as u32
        );
    }
    assert_eq!(
        command_state(Action::Convert(Format::Png), Some(&available)),
        ECS_ENABLED.0 as u32
    );
    assert_eq!(
        command_state(Action::Convert(Format::Jpg), Some(&available)),
        ECS_HIDDEN.0 as u32
    );
    assert_eq!(
        command_state(Action::Undo, Some(&available)),
        ECS_HIDDEN.0 as u32
    );
    assert_eq!(
        command_state(Action::Smaller, Some(&available)),
        ECS_HIDDEN.0 as u32
    );
}
#[test]
fn more_formats_come_from_detection_and_intersect() {
    let video = |source: &str| {
        plan::availability(plan::Detection {
            kind: plan::Kind::Video,
            source: source.into(),
            animated: false,
        })
    };
    assert_eq!(video("mp4").more.len(), 4);
    assert_eq!(video("mp4").more.last(), Some(&Format::Gif));
    let gif = |animated| {
        plan::availability(plan::Detection {
            kind: plan::Kind::Image,
            source: "gif".into(),
            animated,
        })
    };
    assert!(gif(false).more.is_empty());
    assert_eq!(gif(true).more, [Format::Mp4, Format::Webm]);
    // A video and an animated GIF share no "more" target.
    assert!(intersect([video("mp4"), gif(true)]).more.is_empty());
    // Pending guesses list the video targets and nothing for images.
    assert!(!plan::guess(&["clip.mp4".into()]).more.is_empty());
    assert!(plan::guess(&["anim.gif".into()]).more.is_empty());
    let available = video("mp4");
    let more = |f| command_state(Action::ConvertMore(f), Some(&available));
    assert_eq!(more(Format::Mp3), ECS_ENABLED.0 as u32);
    assert_eq!(more(Format::Png), ECS_HIDDEN.0 as u32);
}
/// The flyout as the titles Explorer would show, in order.
fn menu_titles(a: &Availability) -> Vec<String> {
    submenu_actions(a).into_iter().map(title).collect()
}

fn detected(kind: plan::Kind, source: &str, animated: bool) -> Availability {
    plan::availability(plan::Detection {
        kind,
        source: source.into(),
        animated,
    })
}

#[test]
fn menu_lists_formats_then_labeled_lossy_targets_then_smaller_then_undo() {
    let mut video = detected(plan::Kind::Video, "mp4", false);
    video.undo = true;
    let titles = menu_titles(&video);
    let first_labeled = titles.iter().position(|t| t == "MP3 (audio only)").unwrap();
    assert_eq!(
        titles[first_labeled..],
        [
            "MP3 (audio only)",
            "WAV (audio only)",
            "FLAC (audio only)",
            "GIF (no sound)",
            "Smaller",
            "Remove audio",
            "Undo conversion",
        ],
        "labeled items, then Smaller, Remove audio, and Undo"
    );
    assert_eq!(
        submenu_actions(&video)[..first_labeled],
        video
            .targets
            .iter()
            .copied()
            .map(Action::Convert)
            .collect::<Vec<_>>(),
        "the normal formats come first"
    );
    let mut gif = detected(plan::Kind::Image, "gif", true);
    gif.undo = true;
    let titles = menu_titles(&gif);
    assert_eq!(
        titles[titles.len() - 4..],
        ["MP4 (video)", "WEBM (video)", "Smaller", "Undo conversion"]
    );
    // A still PNG has nothing labeled: formats, Smaller, Remove location and camera info, Undo.
    let mut png = detected(plan::Kind::Image, "png", false);
    png.undo = true;
    let titles = menu_titles(&png);
    assert!(titles.iter().all(|t| !t.contains('(')));
    assert_eq!(
        titles[titles.len() - 3..],
        [
            "Smaller",
            "Remove location and camera info",
            "Undo conversion"
        ]
    );
    assert!(menu_titles(&Availability::default()).is_empty());
}
#[test]
fn every_lossy_target_has_a_label_that_names_what_it_drops() {
    use plan::Kind;
    for (kind, source, animated) in [
        (Kind::Video, "mp4", false),
        (Kind::Video, "mkv", false),
        (Kind::Image, "gif", true),
    ] {
        for format in detected(kind, source, animated).more {
            assert!(
                LOSSY_DROPS.iter().any(|(f, _)| *f == format),
                "{format:?} needs a LOSSY_DROPS entry"
            );
            assert!(lossy_title(format).ends_with(')'), "{format:?}");
        }
    }
}
#[test]
fn the_first_labeled_item_gets_a_separator_only_below_normal_formats() {
    let video = detected(plan::Kind::Video, "mp4", false);
    let flags = |a: &Availability, f| {
        let mut item = ShellCommand::new(Action::ConvertMore(f), None, 0);
        item.listed = Some(a.clone());
        let command: IExplorerCommand = item.into();
        unsafe { command.GetFlags() }.unwrap()
    };
    assert_eq!(flags(&video, Format::Mp3), ECF_SEPARATORBEFORE.0 as u32);
    assert_eq!(flags(&video, Format::Wav), ECF_DEFAULT.0 as u32);
    let only_lossy = Availability {
        more: vec![Format::Mp3],
        ..Default::default()
    };
    assert_eq!(flags(&only_lossy, Format::Mp3), ECF_DEFAULT.0 as u32);
}
#[test]
fn pending_menu_follows_the_guess_so_it_is_never_an_empty_flyout() {
    assert_eq!(menu_state(None, &["clip.mp4".into()]), ECS_ENABLED.0 as u32);
    assert_eq!(menu_state(None, &["data.xyz".into()]), ECS_HIDDEN.0 as u32);
    // A finished probe wins over the guess, in both directions.
    assert_eq!(
        menu_state(Some(&Availability::default()), &["clip.mp4".into()]),
        ECS_HIDDEN.0 as u32
    );
    let undo_only = Availability {
        undo: true,
        ..Default::default()
    };
    assert_eq!(
        menu_state(Some(&undo_only), &["data.xyz".into()]),
        ECS_ENABLED.0 as u32
    );
}
#[test]
fn listed_items_ignore_a_probe_that_finishes_differently() {
    // The bug: items re-read a probe finishing later with no "more" targets and hid, leaving the
    // submenu empty. A listed item keeps the state it was listed with.
    let listed = plan::guess(&["clip.mp4".into()]);
    let mut item = ShellCommand::new(Action::ConvertMore(Format::Mp3), None, 0);
    item.listed = Some(listed);
    let command: IExplorerCommand = item.into();
    let state = unsafe { command.GetState(None, false) };
    assert_eq!(state.unwrap(), ECS_ENABLED.0 as u32);
}
#[test]
fn more_commands_have_their_own_stable_guids() {
    let normal = GUID::from_u128(0x2a58d248_1c54_4f95_991b_b60954ca4300 + 4);
    let more = GUID::from_u128(0x2a58d248_1c54_4f95_991b_b60954ca4600 + 4);
    assert_ne!(normal, more);
    assert_eq!(canonical_offset(Format::Gif), 4);
}
#[test]
fn canonical_guids_are_stable() {
    // Published GUID offsets for these representative submenu commands.
    const WEBP_OFFSET: u128 = 0;
    const MP4_OFFSET: u128 = 5;
    const MD_OFFSET: u128 = 16;
    assert_eq!(canonical_offset(Format::Webp), WEBP_OFFSET);
    assert_eq!(canonical_offset(Format::Mp4), MP4_OFFSET);
    assert_eq!(canonical_offset(Format::Md), MD_OFFSET);
}
#[test]
fn no_listed_command_has_subcommands_of_its_own() {
    // Explorer draws a flyout inside Flip's flyout empty (IExplorerCommand::EnumSubCommands).
    let mut every = detected(plan::Kind::Video, "mp4", false);
    every.undo = true;
    for a in [
        every,
        detected(plan::Kind::Image, "png", false),
        detected(plan::Kind::Image, "gif", true),
    ] {
        for action in submenu_actions(&a) {
            let command: IExplorerCommand = ShellCommand::new(action, None, 0).into();
            let flags = unsafe { command.GetFlags() }.unwrap();
            assert_eq!(flags & ECF_HASSUBCOMMANDS.0 as u32, 0, "{action:?}");
        }
    }
}

#[test]
fn remove_location_and_camera_info_is_offered_for_jpeg_png_and_webp_only() {
    use plan::Kind;
    for (source, offered) in [
        ("jpg", true),
        ("png", true),
        ("webp", true),
        ("gif", false),
        ("bmp", false),
        ("avif", false),
        ("heic", false),
    ] {
        let kind = if source == "heic" {
            Kind::Heic
        } else {
            Kind::Image
        };
        let a = detected(kind, source, false);
        assert_eq!(a.strip, offered, "{source}");
        assert_eq!(
            menu_titles(&a)
                .iter()
                .any(|t| t == "Remove location and camera info"),
            offered,
            "{source}"
        );
    }
    assert!(!detected(Kind::Video, "mp4", false).strip);
    // Every selected file must support it, and the extension guess says the same while a probe is pending.
    let jpg = plan::guess(&["a.jpg".into()]);
    let both = plan::guess(&["a.jpg".into(), "b.gif".into()]);
    assert!(jpg.strip && !both.strip);
}

#[test]
fn remove_audio_is_offered_for_videos_only_and_sits_before_undo() {
    use plan::Kind;
    for source in ["mp4", "mov", "mkv", "webm"] {
        let mut video = detected(Kind::Video, source, false);
        video.undo = true;
        let titles = menu_titles(&video);
        assert_eq!(
            titles[titles.len() - 2..],
            ["Remove audio", "Undo conversion"],
            "{source}"
        );
    }
    assert!(!detected(Kind::Image, "gif", true).mute);
    assert!(!detected(Kind::Audio, "mp3", false).mute);
    let mixed = plan::guess(&["a.mp4".into(), "b.jpg".into()]);
    assert!(plan::guess(&["a.mp4".into()]).mute && !mixed.mute);
}

#[test]
fn the_menu_examples_in_the_design_doc_are_the_real_lists() {
    // apps/flip/docs/design.md, "The Flip menu", lists these three flyouts; change both together.
    use plan::Kind;
    let titles = |kind, source, animated| menu_titles(&detected(kind, source, animated)).join(", ");
    assert_eq!(
        titles(Kind::Image, "png", false),
        "WEBP, JPG, PNG, AVIF, GIF, Smaller, Remove location and camera info"
    );
    assert_eq!(
        titles(Kind::Video, "mp4", false),
        "MP4, MOV, WEBM, MKV, MP3 (audio only), WAV (audio only), FLAC (audio only), GIF (no sound), Smaller, Remove audio"
    );
    assert_eq!(
        titles(Kind::Image, "gif", true),
        "WEBP, JPG, PNG, AVIF, GIF, MP4 (video), WEBM (video), Smaller"
    );
}
