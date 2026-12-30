//! The visibility rule, decisions, warm-ups, resets, and revalidation against fake checkers.
use super::*;
use crate::store::tests::sample;
use std::sync::atomic::AtomicUsize;

/// Denies the folders with these references and counts every check.
struct Counting {
    denied: Vec<u64>,
    checks: Arc<AtomicUsize>,
}

impl Access for Counting {
    fn may_list(&self, folder: Folder) -> Result<bool, String> {
        self.checks.fetch_add(1, Ordering::Relaxed);
        Ok(!self.denied.contains(&folder.reference))
    }
}

/// Second review: a warm-up's result computed before a reset must never be published after it.
#[test]
fn a_warm_up_result_from_before_a_reset_is_not_published() {
    let store = sample();
    let proj = slot_of(&store, "C:\\proj");
    let decisions = Decisions::new(store.layout(), 0, store.folders.len());
    let epoch = decisions.epoch.load(Ordering::SeqCst);
    assert!(decisions.publish(proj, SHOWN, epoch));
    decisions.reset(&[proj], &store, 1);
    assert_eq!(decisions.state(proj), UNKNOWN);
    assert!(!decisions.publish(proj, SHOWN, epoch));
    assert_eq!(decisions.state(proj), UNKNOWN);
    assert!(!decisions.finish(epoch));
    assert!(!decisions.complete.load(Ordering::SeqCst));
}

/// Second review: warm-ups are capped across clients, and a client with an identity of its own (new on
/// every connection) is never warmed up.
#[test]
fn warm_ups_are_capped_and_unshared_clients_get_none() {
    let store = sample();
    let visibility = Visibility::new(log);
    visibility.workers.store(MAX_WARM_UPS, Ordering::SeqCst);
    let (client, _) = counting("capped", &[]);
    let _ = visibility.view(&client, &store, true);
    let warming = |v: &Visibility| {
        v.kept.lock().unwrap()[0]
            .decisions
            .warming
            .load(Ordering::SeqCst)
    };
    assert!(!warming(&visibility), "no worker free");
    assert_eq!(visibility.workers.load(Ordering::SeqCst), MAX_WARM_UPS);

    let visibility = Visibility::new(log);
    let (mut client, _) = counting("unshared", &[]);
    client.unshared = true;
    let _ = visibility.view(&client, &store, true);
    assert!(!warming(&visibility));
    assert!(
        !visibility.kept.lock().unwrap()[0]
            .decisions
            .complete
            .load(Ordering::SeqCst)
    );
}

/// Shows everything, recording the security ID each check was given and each `renew`.
#[derive(Default)]
struct Recording {
    given: Mutex<Vec<u32>>,
    renewed: AtomicUsize,
}

impl Access for Recording {
    fn may_list(&self, folder: Folder) -> Result<bool, String> {
        self.given.lock().unwrap().push(folder.security);
        Ok(true)
    }

    fn renew(&self) {
        self.renewed.fetch_add(1, Ordering::SeqCst);
    }
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + crate::UNHURRIED;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// With the index behind, checks get no stored ID (they read the record). Past the maximum age a
/// revalidation forgets the answers by ID and decides every folder from its record while the old decisions
/// keep serving, then replaces them.
#[test]
fn checks_read_records_when_the_index_is_behind_and_revalidation_replaces_old_decisions() {
    let mut store = sample();
    for s in 0..store.folders.len() {
        store.folder_security[s] = 0x100 + s as u32;
    }
    let proj = slot_of(&store, "C:\\proj");
    let recording = Arc::new(Recording::default());
    let client = Client {
        identity: b"a".as_slice().into(),
        admin: false,
        unshared: false,
        access: recording.clone(),
    };
    // Long enough that a loaded test machine finishes the revalidation well within it.
    let max_age = Duration::from_secs(2);
    let visibility = Visibility::with(log, max_age, true);
    assert!(visibility.view(&client, &store, false).shows(proj));
    assert!(recording.given.lock().unwrap().iter().all(|&id| id == 0));
    recording.given.lock().unwrap().clear();

    let _ = visibility.view(&client, &store, true);
    let kept = |f: &dyn Fn(&Kept) -> bool| f(&visibility.kept.lock().unwrap()[0]);
    wait_for("the warm-up", || {
        kept(&|k| k.decisions.complete.load(Ordering::SeqCst))
    });
    assert!(recording.given.lock().unwrap().iter().all(|&id| id != 0));
    recording.given.lock().unwrap().clear();
    let first_made = visibility.kept.lock().unwrap()[0].decisions.made;

    std::thread::sleep(max_age);
    let first = kept(&|k| k.decisions.made.elapsed() >= max_age);
    assert!(first);
    assert!(visibility.view(&client, &store, true).shows(proj));
    assert_eq!(recording.renewed.load(Ordering::SeqCst), 1);
    wait_for("the revalidation", || {
        kept(&|k| {
            k.next
                .as_ref()
                .is_some_and(|n| n.complete.load(Ordering::SeqCst))
        })
    });
    assert!(!recording.given.lock().unwrap().is_empty());
    assert!(recording.given.lock().unwrap().iter().all(|&id| id == 0));
    let _ = visibility.view(&client, &store, true);
    // The revalidated decisions replaced the old ones, compared by instant rather than age. On a loaded machine
    // the revalidation itself can outlast `max_age`, and then the swap rightly starts the next one at once
    // (`Visibility::stored`); otherwise none is running (both seen in full gates on a desktop PC, 2026-11-23).
    assert!(kept(&|k| k.decisions.made > first_made
        && (k.next.is_none() || k.decisions.made.elapsed() >= max_age)));
}

/// A client denied the sample's folders at `denied`, and its check count.
fn counting(identity: &str, denied: &[&str]) -> (Client, Arc<AtomicUsize>) {
    let store = sample();
    let checks = Arc::new(AtomicUsize::new(0));
    let denied = denied
        .iter()
        .map(|path| store.folder_reference[slot_of(&store, path) as usize])
        .collect();
    let client = Client {
        identity: identity.as_bytes().into(),
        admin: false,
        unshared: false,
        access: Arc::new(Counting {
            denied,
            checks: checks.clone(),
        }),
    };
    (client, checks)
}

/// Without the warm-up, so the tests count only the checks searches make.
fn visibility() -> Visibility {
    Visibility::with(log, DECISIONS_MAX_AGE, false)
}

fn slot_of(store: &Store, path: &str) -> u32 {
    (0..store.folders.len() as u32)
        .find(|&s| {
            store.folders[s as usize] != NONE && store.full_path(store.folders[s as usize]) == path
        })
        .unwrap()
}

fn log(_: &str) {}

#[test]
fn a_folder_shows_only_when_it_and_every_folder_above_it_may_be_listed() {
    let store = sample();
    let visibility = visibility();
    let (client, checks) = counting("a", &["C:\\Users"]);
    let view = visibility.view(&client, &store, true);
    assert!(view.shows(slot_of(&store, "C:\\proj")));
    assert!(!view.shows(slot_of(&store, "C:\\Users")));
    // Below a hidden folder nothing more is checked.
    let made = checks.load(Ordering::Relaxed);
    assert!(!view.shows(slot_of(&store, "C:\\Users\\ellis\\dev")));
    assert_eq!(checks.load(Ordering::Relaxed), made);
}

#[test]
fn decisions_are_kept_across_views_of_one_identity_and_dropped_on_a_security_change_layout_or_age()
{
    let mut store = sample();
    let visibility = visibility();
    let (client, checks) = counting("a", &[]);
    let deep = slot_of(&store, "C:\\Users\\ellis\\dev");
    assert!(visibility.view(&client, &store, true).shows(deep));
    let first = checks.load(Ordering::Relaxed);
    assert!(
        first >= 3,
        "the root, Users, ellis, and dev are each checked once"
    );
    assert!(visibility.view(&client, &store, true).shows(deep));
    assert_eq!(checks.load(Ordering::Relaxed), first, "kept");
    // A folder's security ID changed (the follower read a descriptor change): that folder and everything
    // below it are made again, nothing else.
    let proj = slot_of(&store, "C:\\proj");
    store.set_folder_security(proj, store.folder_security_of(proj) + 1);
    assert!(visibility.view(&client, &store, true).shows(deep));
    assert_eq!(checks.load(Ordering::Relaxed), first, "dev's chain kept");
    let ellis = slot_of(&store, "C:\\Users\\ellis");
    store.set_folder_security(ellis, store.folder_security_of(ellis) + 1);
    assert!(visibility.view(&client, &store, true).shows(deep));
    assert_eq!(checks.load(Ordering::Relaxed), first + 2, "ellis and dev");
    // A merge renumbers the slots: made again.
    let merged = store.merged().unwrap();
    store.install(merged);
    let deep = slot_of(&store, "C:\\Users\\ellis\\dev");
    assert!(visibility.view(&client, &store, true).shows(deep));
    assert_eq!(checks.load(Ordering::Relaxed), 2 * first + 2);
    // With the index behind, decisions come from the records apart from the store's, kept briefly.
    assert!(visibility.view(&client, &store, false).shows(deep));
    assert!(visibility.view(&client, &store, false).shows(deep));
    assert_eq!(checks.load(Ordering::Relaxed), 3 * first + 2);
    assert!(visibility.view(&client, &store, true).shows(deep));
    assert_eq!(
        checks.load(Ordering::Relaxed),
        3 * first + 2,
        "stored ones kept"
    );
    // Past twice the maximum age without a finished revalidation: decided from the records, as when the
    // index is behind (made once, then kept briefly), however often the stored decisions are replaced.
    let aging = Visibility::with(log, Duration::ZERO, false);
    let view = aging.view(&client, &store, true);
    assert!(!view.ids_current());
    view.shows(deep);
    aging.view(&client, &store, true).shows(deep);
    assert_eq!(checks.load(Ordering::Relaxed), 4 * first + 2);
}

#[test]
fn identities_keep_their_own_decisions_and_at_most_kept_clients_stay() {
    let store = sample();
    let visibility = visibility();
    let (open, _) = counting("open", &[]);
    let (shut, _) = counting("shut", &["C:\\proj"]);
    let proj = slot_of(&store, "C:\\proj");
    assert!(visibility.view(&open, &store, true).shows(proj));
    assert!(!visibility.view(&shut, &store, true).shows(proj));
    assert!(visibility.view(&open, &store, true).shows(proj));
    let one_client = store.folders.len();
    assert_eq!(visibility.bytes(), 2 * one_client);
    for i in 0..KEPT_CLIENTS + 2 {
        let (client, _) = counting(&format!("other {i}"), &[]);
        visibility.view(&client, &store, true).shows(proj);
    }
    assert_eq!(visibility.kept(), KEPT_CLIENTS);
    assert_eq!(visibility.bytes(), KEPT_CLIENTS * one_client);
}

#[test]
fn unshared_clients_take_turns_in_one_slot_and_leave_the_others_kept() {
    let store = sample();
    let visibility = visibility();
    let proj = slot_of(&store, "C:\\proj");
    let names: Vec<String> = (0..KEPT_CLIENTS - 1).map(|i| format!("user {i}")).collect();
    for name in &names {
        let (client, _) = counting(name, &[]);
        visibility.view(&client, &store, true).shows(proj);
    }
    // A run of unshared connections, each its own identity, as a restricted token gets.
    for i in 0..KEPT_CLIENTS * 3 {
        let (mut client, _) = counting(&format!("unshared {i}"), &[]);
        client.unshared = true;
        visibility.view(&client, &store, true).shows(proj);
    }
    assert_eq!(visibility.kept(), KEPT_CLIENTS);
    let kept = visibility.kept.lock().unwrap();
    assert_eq!(kept.iter().filter(|k| k.unshared).count(), 1);
    for name in &names {
        let (client, _) = counting(name, &[]);
        assert!(
            kept.iter().any(|k| k.identity == client.identity),
            "{name} was pushed out"
        );
    }
}

#[test]
fn folders_added_since_grow_the_decisions_and_keep_the_old_ones() {
    let mut store = sample();
    let visibility = visibility();
    let (client, checks) = counting("a", &[]);
    let proj = slot_of(&store, "C:\\proj");
    visibility.view(&client, &store, true).shows(proj);
    let made = checks.load(Ordering::Relaxed);
    // A made-up reference: record 99,999, sequence 1.
    let added = store
        .add_folder(crate::store::ROOT_SLOT, "added", (1 << 48) | 99_999, 0)
        .unwrap();
    store.settle();
    let view = visibility.view(&client, &store, true);
    assert!(view.shows(proj));
    assert_eq!(
        checks.load(Ordering::Relaxed),
        made,
        "the old decisions are kept"
    );
    assert!(view.shows(added));
    assert_eq!(
        checks.load(Ordering::Relaxed),
        made + 1,
        "only the new folder is checked"
    );
}

#[test]
fn the_warm_up_decides_every_folder_and_hides_what_is_below_a_hidden_one() {
    let store = sample();
    let visibility = Visibility::new(log);
    let (client, _) = counting("a", &["C:\\Users"]);
    // Any search starts it; this one checks nothing itself (the root alone).
    let _ = visibility.view(&client, &store, true);
    let live: Vec<u32> = (0..store.folders.len() as u32)
        .filter(|&s| store.folders[s as usize] != NONE)
        .collect();
    let deadline = Instant::now() + crate::UNHURRIED;
    while live
        .iter()
        .any(|&s| visibility.states()[s as usize] == UNKNOWN)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    let states = visibility.states();
    let state = |path| states[slot_of(&store, path) as usize];
    assert_eq!(state("C:\\proj"), SHOWN);
    assert_eq!(state("C:\\Users"), HIDDEN);
    assert_eq!(state("C:\\Users\\ellis\\dev"), HIDDEN);
    assert!(live.iter().all(|&s| states[s as usize] != UNKNOWN));
}

#[test]
fn a_search_out_of_checks_hides_the_rest_for_that_reply_only_and_says_so() {
    let store = sample();
    let mut visibility = visibility();
    visibility.search_checks = 1;
    let (client, checks) = counting("a", &[]);
    let deep = slot_of(&store, "C:\\Users\\ellis\\dev");
    let view = visibility.view(&client, &store, true);
    // The root takes the one check; Users and below are left unknown, not hidden.
    assert!(!view.shows(deep));
    assert!(!view.complete());
    assert_eq!(checks.load(Ordering::Relaxed), 1);
    assert_eq!(visibility.states()[deep as usize], UNKNOWN);
    // The next request has its own budget and goes on from there.
    let view = visibility.view(&client, &store, true);
    assert!(view.shows(slot_of(&store, "C:\\Users")));
    assert!(view.complete());
}

#[test]
fn a_failed_check_hides_and_counts() {
    struct Failing;
    impl Access for Failing {
        fn may_list(&self, _: Folder) -> Result<bool, String> {
            Err("no".into())
        }
    }
    let store = sample();
    let visibility = visibility();
    let client = Client {
        identity: b"f".as_slice().into(),
        admin: false,
        unshared: false,
        access: Arc::new(Failing),
    };
    let view = visibility.view(&client, &store, true);
    assert!(!view.shows(slot_of(&store, "C:\\Users\\ellis\\dev")));
    // The root failed, so nothing below it was checked.
    assert_eq!(view.failures(), 1);
}
