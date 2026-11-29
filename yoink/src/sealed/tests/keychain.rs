//! Tests of the memory of keychain answers and of the time limit on a
//! keychain read.

use super::*;
use pretty_assertions::assert_eq;

// -- the memory of keychain answers ----------------------------------

/// One run resolves the identity several times. Each read can be a
/// keychain prompt, so only the first may reach the keychain.
#[test]
fn memo_asks_once_per_recipient() {
    let memo = KeychainMemo::new();
    let mut asked = 0;
    for _ in 0..3 {
        let item = memo.get("age1a", || {
            asked += 1;
            Ok(None)
        });
        assert!(item.unwrap().is_none());
    }
    assert_eq!(asked, 1);
}

/// The memory is per recipient. A config reload that adds a
/// recipient must not ask again for one that already said "Deny".
#[test]
fn a_longer_list_of_recipients_does_not_ask_again_after_a_refusal() {
    let memo = KeychainMemo::new();
    let deny = |r: &str| {
        memo.get(r, || {
            Err(StoreError::Denied {
                recipient: r.to_string(),
            })
        })
    };
    assert!(keychain_identity_by(deny, &["age1a".to_string()]).is_err());

    // The keychain would now answer, but age1a is remembered as denied.
    let willing = |r: &str| memo.get(r, || Ok(None));
    let list = ["age1a".to_string(), "age1b".to_string()];
    assert!(keychain_identity_by(willing, &list).is_err());

    // Until the operator asks for a retry.
    assert!(memo.forget_failures());
    assert!(keychain_identity_by(willing, &list).is_ok());
}

/// "No item" is normal. It is forgotten, but it is no reason to
/// retry, and an identity that was read stays.
#[test]
fn forget_failures_reports_only_errors() {
    let memo = KeychainMemo::new();
    memo.get("age1found", || Ok(Some(Zeroizing::new("secret".into()))))
        .unwrap();
    memo.get("age1none", || Ok(None)).unwrap();
    assert!(!memo.forget_failures(), "a miss is not a failure");

    // The identity is still remembered: the closure does not run.
    let again = memo.get("age1found", || panic!("asked again")).unwrap();
    assert_eq!(again.unwrap().as_str(), "secret");
    // The miss was forgotten: the closure runs.
    let mut asked = false;
    memo.get("age1none", || {
        asked = true;
        Ok(None)
    })
    .unwrap();
    assert!(asked);

    let unread = memo.get("age1locked", || {
        Err(StoreError::Unavailable("locked".into()))
    });
    assert!(unread.is_err());
    assert!(memo.forget_failures());
}

/// A read in flight holds no lock: a forget (the TUI's drawing
/// thread) returns at once. A second lookup of the same recipient
/// waits for the first and does not ask again.
#[test]
fn a_forget_does_not_wait_for_a_read_in_flight() {
    use std::sync::mpsc;
    use std::time::Duration;
    let memo: &'static KeychainMemo = Box::leak(Box::new(KeychainMemo::new()));
    let (release, released) = mpsc::channel::<()>();
    let first = std::thread::spawn(move || {
        memo.get("age1a", || {
            let _ = released.recv();
            Err(StoreError::Unavailable("locked".into()))
        })
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !memo.in_flight() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(memo.in_flight());

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(memo.forget_failures()));
    let forgot = rx.recv_timeout(Duration::from_secs(5));
    assert_eq!(forgot, Ok(false), "the forget waited for the read");

    let second = std::thread::spawn(move || memo.get("age1a", || panic!("asked twice")));
    release.send(()).unwrap();
    assert!(first.join().unwrap().is_err());
    assert!(second.join().unwrap().is_err());
    assert!(!memo.in_flight());
    assert!(memo.forget_failures());
}

/// `Busy` is no answer about the item, so the memory does not keep
/// it: the next lookup reads the item.
#[test]
fn the_memo_does_not_keep_busy() {
    let memo = KeychainMemo::new();
    let asks = std::cell::Cell::new(0);
    let ask = || {
        asks.set(asks.get() + 1);
        Err(StoreError::Busy { secs: 60 })
    };
    assert!(memo.get("age1a", ask).is_err());
    assert!(memo.get("age1a", ask).is_err());
    assert_eq!(asks.get(), 2);
}

// -- the time limit on a keychain read --------------------------------

/// A store whose every read waits on a prompt nobody answers.
fn slow_store(recipient: &str, identity: &str) -> &'static FakeStore {
    Box::leak(Box::new(FakeStore {
        delay: Some(std::time::Duration::from_millis(300)),
        ..FakeStore::with(recipient, identity)
    }))
}

fn timed(inner: &'static FakeStore) -> crate::base::keychain::TimedStore {
    crate::base::keychain::TimedStore::new(inner, std::time::Duration::from_millis(20))
}

/// Nobody refused, so a read that passed the limit continues with
/// the key files, as a read that cannot ask does.
#[test]
fn a_timed_out_keychain_falls_through_to_the_key_file() {
    let (_tmp, keys, legacy, file_public) = keys_dir_with_one_key();
    let (secret, public) = keygen();
    let store = timed(slow_store(&public, secret.as_str()));
    let r =
        resolve_identity_with(None, None, &store, &keys, &legacy, &[public, file_public]).unwrap();
    assert!(matches!(r.source, IdentitySource::KeysDir(_)));
}

/// With no key file, the error says that the keychain did not
/// answer, that a dialog can wait on the screen, and how to go
/// around the keychain.
#[test]
fn a_timed_out_keychain_and_no_key_file_names_the_dialog() {
    let tmp = tempfile::TempDir::new().unwrap();
    let keys = tmp.path().join("keys");
    let legacy = tmp.path().join("age.key");
    let (secret, public) = keygen();
    let store = timed(slow_store(&public, secret.as_str()));
    let Err(err) = resolve_identity_with(None, None, &store, &keys, &legacy, &[public]) else {
        panic!("the keychain did not answer");
    };
    assert!(
        matches!(err, SealedError::KeychainTimeout { secs: 0 }),
        "{err}"
    );
    assert!(err.is_keychain());
    let text = err.to_string();
    assert!(text.contains("did not answer within 0 seconds"), "{text}");
    assert!(text.contains("dialog"), "{text}");
    assert!(
        text.contains("YOINK_AGE_KEY or YOINK_AGE_KEY_FILE"),
        "{text}"
    );
}

/// The memory keeps the timeout. The read thread returns later with
/// the identity, and that answer must not change the run: the next
/// lookup gets the timeout again, without a new read.
#[test]
fn the_memo_keeps_the_timeout_and_not_a_late_answer() {
    let (secret, public) = keygen();
    let inner = slow_store(&public, secret.as_str());
    let store = timed(inner);
    let memo = KeychainMemo::new();
    let lookup = |r: &str| memo.get(r, || store.get(r));
    let recipients = std::slice::from_ref(&public);
    let gets = || inner.gets.load(std::sync::atomic::Ordering::SeqCst);

    let first = keychain_identity_by(lookup, recipients).unwrap();
    assert!(first.identity.is_none());
    assert_eq!(first.timed_out, Some(0));

    // Let the read thread finish with its answer.
    std::thread::sleep(std::time::Duration::from_secs(1));
    let again = keychain_identity_by(lookup, recipients).unwrap();
    assert!(again.identity.is_none(), "a late answer was used");
    assert_eq!(again.timed_out, Some(0));
    assert_eq!(gets(), 1);

    // A retry (the TUI) forgets the timeout. It gets the late answer,
    // and the keychain is not asked again: no second prompt.
    assert!(memo.forget_failures());
    let retry = keychain_identity_by(lookup, recipients).unwrap();
    assert_eq!(retry.identity.unwrap().to_public().to_string(), public);
    assert_eq!(gets(), 1);
}

/// One item is locked and the next one timed out. The reason is the
/// timeout, so `key export` gives a reason and a fix about one item.
#[test]
fn a_timeout_is_the_reason_over_an_earlier_unavailable_item() {
    use crate::base::keychain::StoreError;
    let get = |r: &str| match r {
        "age1locked" => Err(StoreError::Unavailable("locked".into())),
        _ => Err(StoreError::TimedOut { secs: 60 }),
    };
    let recipients = ["age1locked".to_string(), "age1slow".to_string()];
    let lookup = keychain_identity_by(get, &recipients).unwrap();
    assert_eq!(lookup.timed_out, Some(60));
    let reason = lookup.unavailable.unwrap();
    assert!(
        reason.contains("did not answer within 60 seconds"),
        "{reason}"
    );
}

/// A fast store behind the limit answers as before.
#[test]
fn a_fast_keychain_behind_the_limit_still_works() {
    let (secret, public) = keygen();
    let inner: &'static FakeStore = Box::leak(Box::new(FakeStore::with(&public, secret.as_str())));
    let store = crate::base::keychain::TimedStore::new(inner, std::time::Duration::from_secs(5));
    let tmp = tempfile::TempDir::new().unwrap();
    let r = resolve_identity_with(
        None,
        None,
        &store,
        &tmp.path().join("keys"),
        &tmp.path().join("age.key"),
        std::slice::from_ref(&public),
    )
    .unwrap();
    assert_eq!(r.source, IdentitySource::Keychain);
    assert_eq!(r.identity.to_public().to_string(), public);
}
