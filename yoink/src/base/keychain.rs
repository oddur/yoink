//! The age identity in the operating system's credential store.
//!
//! On macOS the store is the login keychain. Each identity is one
//! generic-password item: service [`SERVICE`], account = the age
//! recipient (`age1…`), value = the identity (`AGE-SECRET-KEY-1…`).
//! To decrypt, yoink asks for one item per recipient by name. It
//! searches the keychain only for item names (`key list`), never for
//! a secret.
//!
//! The point is narrow: no plaintext key on disk or in backups. An item
//! in the login keychain is encrypted with the login password, and
//! macOS prompts before another program can read it. It is not a
//! hardware boundary.
//!
//! Other platforms get [`NoStore`], which holds nothing and reports
//! that the feature is not available.

use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

use thiserror::Error;
use zeroize::Zeroizing;

/// Keychain service name of every yoink identity item.
pub const SERVICE: &str = "is.yoink.age-identity";

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum StoreError {
    /// The user said no on the system prompt. Identity resolution stops
    /// here: a refusal must not be bypassed through a copy on disk.
    #[error(
        "access to the keychain item for {recipient} was denied — allow yoink in the \
         keychain prompt, or set YOINK_AGE_KEY / YOINK_AGE_KEY_FILE"
    )]
    Denied { recipient: String },
    /// The store cannot answer: a locked keychain, an item that needs a
    /// permission macOS cannot ask for (prompts are off in an SSH
    /// session), or a platform without a store. Identity resolution
    /// continues with the key files.
    #[error("the keychain is not available: {0}{note}", note = ssh_note())]
    Unavailable(String),
    /// The read did not return within the time limit. A system prompt
    /// is probably open where nobody answers it. Nobody refused, so
    /// identity resolution continues with the key files, as for
    /// [`StoreError::Unavailable`]. See [`TimedStore`].
    #[error("the keychain did not answer within {secs} seconds")]
    TimedOut { secs: u64 },
    /// The item was not read with a prompt, because a read that passed
    /// the time limit still waits on its prompt. A read with prompts
    /// off did not get the item either. Not an answer about the item:
    /// a later read can ask. Identity resolution handles it as
    /// [`StoreError::TimedOut`]. See [`TimedStore`].
    #[error(
        "the keychain did not read this item: a keychain dialog is open, and it waited more \
         than {secs} seconds"
    )]
    Busy { secs: u64 },
    /// A write or a delete did not return within the time limit. Its
    /// thread cannot be stopped, so the item can still change later.
    /// `change` says what the call was to do: "stored" or "deleted".
    #[error(
        "the keychain did not answer within {secs} seconds, so the item may or may not be \
         {change}. A keychain dialog is probably open on the Mac's screen. Check the item \
         with `yoink secrets key list --all`"
    )]
    NoAnswer { secs: u64, change: &'static str },
}

/// How long yoink waits for one keychain read. A read that needs
/// permission waits until a person answers the system prompt, and
/// that includes typing the login password. A minute is enough for a
/// person at the Mac, and short enough that a prompt nobody sees (a
/// remote session that is not found as SSH) does not hang the run.
pub const READ_LIMIT: Duration = Duration::from_secs(60);

/// One item of the store, without its secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredItem {
    pub recipient: String,
    /// The name shown in Keychain Access. yoink writes the project
    /// there when it creates the item. A note for people; lookups go
    /// by recipient.
    pub label: String,
}

/// The item name for a project: what Keychain Access shows.
#[must_use]
pub fn label_for(project: &str) -> String {
    format!("yoink age key: {project}")
}

/// A place that holds age identities, addressed by recipient.
pub trait IdentityStore: Send + Sync {
    /// False on a platform without a store. The key commands use it to
    /// say "macOS only" instead of a confusing lookup failure.
    fn supported(&self) -> bool;
    /// The identity for `recipient`, or `None` when no item exists.
    fn get(&self, recipient: &str) -> Result<Option<Zeroizing<String>>, StoreError>;
    /// [`Self::get`] with keychain prompts off (see [`no_prompts`]). An
    /// item that needs a question fails, and no dialog opens.
    fn get_quiet(&self, recipient: &str) -> Result<Option<Zeroizing<String>>, StoreError> {
        let quiet = no_prompts();
        if !quiet.active() {
            return Err(StoreError::Unavailable(
                "keychain prompts could not be turned off".into(),
            ));
        }
        self.get(recipient)
    }
    /// Create or replace the item for `recipient`. `label` names a new
    /// item; an item that exists keeps the name it has.
    fn set(&self, recipient: &str, identity: &str, label: &str) -> Result<(), StoreError>;
    /// Every yoink item in the store, without the secrets. Reads names
    /// only, so the store does not ask for access to a secret.
    fn list(&self) -> Result<Vec<StoredItem>, StoreError> {
        Ok(Vec::new())
    }
    /// Remove the item. `false` when there was none.
    fn delete(&self, recipient: &str) -> Result<bool, StoreError>;
}

/// Held while yoink must not put up a keychain prompt. See [`no_prompts`].
pub struct NoPrompts {
    active: bool,
}

impl NoPrompts {
    /// False when prompts could not be turned off. The caller must then
    /// stay away from the keychain: a read can still open a dialog.
    #[must_use]
    pub fn active(&self) -> bool {
        self.active
    }
}

/// How many [`NoPrompts`] values are alive, and the lock they share.
/// Guards nest (a whole run over SSH, plus `key list` inside it); only
/// the last one to go turns prompts back on.
#[cfg(target_os = "macos")]
static QUIET: std::sync::Mutex<(
    usize,
    Option<security_framework::os::macos::keychain::KeychainUserInteractionLock>,
)> = std::sync::Mutex::new((0, None));

/// Turn keychain prompts off until the returned value is dropped. A
/// read that would prompt fails instead, and identity resolution
/// treats that as "the keychain cannot answer".
///
/// Used where a system dialog must never open: shell completion, the
/// key list, and every command in an SSH session.
#[must_use]
pub fn no_prompts() -> NoPrompts {
    #[cfg(target_os = "macos")]
    {
        use security_framework::os::macos::keychain::SecKeychain;
        let mut quiet = QUIET
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if quiet.0 == 0 {
            quiet.1 = SecKeychain::disable_user_interaction().ok();
        }
        let active = quiet.1.is_some();
        if active {
            quiet.0 += 1;
        }
        NoPrompts { active }
    }
    #[cfg(not(target_os = "macos"))]
    {
        // No store, so no prompt to turn off.
        NoPrompts { active: true }
    }
}

/// True while a [`NoPrompts`] value holds prompts off. Callers ask this,
/// not the environment, when they need to know whether a keychain read
/// can open a dialog.
#[must_use]
pub fn prompts_off() -> bool {
    #[cfg(target_os = "macos")]
    {
        QUIET
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
            .is_some()
    }
    #[cfg(not(target_os = "macos"))]
    {
        // No store, so no prompt.
        true
    }
}

impl Drop for NoPrompts {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if self.active {
            let mut quiet = QUIET
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            quiet.0 = quiet.0.saturating_sub(1);
            if quiet.0 == 0 {
                quiet.1 = None;
            }
        }
    }
}

/// The store of this platform. Every call goes to the keychain, and a
/// read waits at most [`READ_LIMIT`]. Identity resolution remembers its
/// own result for the run; see `sealed::resolve_identity`.
#[must_use]
pub fn system_store() -> &'static dyn IdentityStore {
    #[cfg(target_os = "macos")]
    {
        static KEYCHAIN: TimedStore = TimedStore::new(&macos::Keychain, READ_LIMIT);
        &KEYCHAIN
    }
    #[cfg(not(target_os = "macos"))]
    {
        &NoStore
    }
}

/// True when the environment says this is an SSH session.
///
/// macOS cannot show the keychain prompt in one. yoink therefore turns
/// prompts off for the whole run (see `run` in main.rs) and still
/// tries the keychain: a read that needs no question works, and one
/// that does fails at once instead of waiting on a dialog nobody sees.
///
/// The variables can be stale, for example in a tmux session that was
/// started over SSH and is used at the Mac later. That is why this is
/// a reason to stay quiet, and not a reason to refuse.
#[must_use]
pub fn in_ssh_session() -> bool {
    ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
}

fn ssh_note() -> &'static str {
    if in_ssh_session() {
        " (this looks like an SSH session, where the macOS keychain does not work)"
    } else {
        ""
    }
}

/// What to do when the keychain did not hand out the key.
#[must_use]
pub fn advice() -> &'static str {
    advice_for(in_ssh_session())
}

fn advice_for(in_ssh_session: bool) -> &'static str {
    if in_ssh_session {
        "This looks like an SSH session, where macOS cannot ask for permission, so the \
         keychain usually does not work here. Set YOINK_AGE_KEY or YOINK_AGE_KEY_FILE for \
         this session, or run yoink on the Mac itself. If yoink already has access and \
         the keychain is only locked, `security unlock-keychain` unlocks it."
    } else {
        "If the key is in the keychain, unlock the keychain and allow yoink. Otherwise set \
         YOINK_AGE_KEY or YOINK_AGE_KEY_FILE, or create a key with `yoink secrets key generate`."
    }
}

/// What the store said about one recipient.
type Item = Answer<Option<Zeroizing<String>>>;

/// What the store said about one call.
type Answer<T> = Result<T, StoreError>;

/// A store whose `get` waits at most a fixed time.
///
/// The read runs on its own thread, and the caller waits for the answer
/// on a channel. That works from any caller, sync or async, and needs
/// no runtime. A read that needs permission blocks until a person
/// answers the system prompt. Without a limit, a prompt that nobody
/// sees blocks yoink for ever, and in the TUI it freezes the screen.
///
/// After the limit, the caller gets [`StoreError::TimedOut`]. The read
/// thread cannot be stopped: it waits for the prompt. The caller has
/// already gone on with the timeout (a key file, or an error), and an
/// answer that arrives later must not change the result of the run.
/// The memory of identity resolution keeps the timeout, so the run does
/// not ask again. A late identity is kept here for one later `get` of
/// its recipient: a long session (the TUI) that forgets the timeout
/// gets the identity then, and the person does not answer a second
/// prompt. Each other late answer is dropped.
///
/// While that late read waits, a new `get` for the same recipient
/// returns [`StoreError::TimedOut`] at once. A `get` for another
/// recipient reads with prompts off ([`IdentityStore::get_quiet`]), so
/// no second dialog opens. An item that needs no question is read, and
/// an item that needs one gives [`StoreError::Busy`]. Prompts are off
/// for the whole process during that read, because macOS keeps that
/// setting per process.
///
/// The Security framework source shows no lock that puts all calls of a
/// process in a line. But if the quiet read waits for the open dialog
/// all the same, it also stops at the limit. Then each new `get` gives
/// [`StoreError::Busy`] at once, until the late reads return. Thus one
/// run waits at most two limits, also for several recipients.
///
/// `set` and `delete` wait at most the same limit. A write to a locked
/// keychain, or to an item that needs permission, also opens a dialog.
/// After the limit the caller gets [`StoreError::NoAnswer`]: the call
/// can still complete later, so the item may or may not have changed.
/// The commands stop on that error before they delete a key file. `list`
/// reads names only and passes through without a limit.
pub struct TimedStore {
    inner: &'static dyn IdentityStore,
    limit: Duration,
    late: Mutex<Late>,
}

#[derive(Default)]
struct Late {
    /// The reads that passed the limit and have not returned yet.
    reads: Vec<LateRead>,
    /// The identities that late reads returned, by recipient.
    kept: std::collections::BTreeMap<String, Zeroizing<String>>,
}

impl Late {
    /// Move the answers of the late reads that returned to `kept`.
    fn collect(&mut self) {
        let Self { reads, kept } = self;
        reads.retain(|read| match read.answer.try_recv() {
            Err(mpsc::TryRecvError::Empty) => true,
            Ok(Ok(Some(identity))) => {
                kept.insert(read.recipient.clone(), identity);
                false
            }
            // Another answer, or a thread that panicked: dropped here
            // (and zeroized with it).
            _ => false,
        });
    }
}

/// A read of [`TimedStore`] that passed the limit.
struct LateRead {
    recipient: String,
    /// The read had prompts off.
    quiet: bool,
    answer: mpsc::Receiver<Item>,
}

impl TimedStore {
    #[must_use]
    pub const fn new(inner: &'static dyn IdentityStore, limit: Duration) -> Self {
        Self {
            inner,
            limit,
            late: Mutex::new(Late {
                reads: Vec::new(),
                kept: std::collections::BTreeMap::new(),
            }),
        }
    }

    fn timed_out(&self) -> StoreError {
        StoreError::TimedOut {
            secs: self.limit.as_secs(),
        }
    }

    fn busy(&self) -> StoreError {
        StoreError::Busy {
            secs: self.limit.as_secs(),
        }
    }

    /// Read `recipient` on a thread of its own, and wait at most the
    /// limit. `Err` holds the answer channel of a read that passed it.
    fn read(&self, recipient: &str, quiet: bool) -> Result<Item, mpsc::Receiver<Item>> {
        let owned = recipient.to_string();
        self.limited(move |inner| {
            if quiet {
                inner.get_quiet(&owned)
            } else {
                inner.get(&owned)
            }
        })
    }

    /// Run `call` on a thread of its own, and wait at most the limit.
    /// `Err` holds the answer channel of a call that passed it.
    fn limited<T: Send + 'static>(
        &self,
        call: impl FnOnce(&'static dyn IdentityStore) -> Answer<T> + Send + 'static,
    ) -> Result<Answer<T>, mpsc::Receiver<Answer<T>>> {
        // Capacity 1: the thread never blocks on the send, also when
        // nobody receives any more.
        let (tx, rx) = mpsc::sync_channel(1);
        let inner = self.inner;
        let started = std::thread::Builder::new()
            .name("keychain-call".into())
            .spawn(move || {
                let _ = tx.send(call(inner));
            });
        if let Err(e) = started {
            return Ok(Err(StoreError::Unavailable(format!(
                "cannot start the keychain call: {e}"
            ))));
        }
        match rx.recv_timeout(self.limit) {
            Ok(answer) => Ok(answer),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(rx),
            // The thread ended without an answer: it panicked.
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(Err(StoreError::Unavailable(
                "the keychain call stopped without an answer".into(),
            ))),
        }
    }

    /// A write or a delete of the item of `recipient`, under the limit.
    /// Held lock: one keychain call at a time, as for reads.
    fn change<T: Send + 'static>(
        &self,
        recipient: &str,
        change: &'static str,
        call: impl FnOnce(&'static dyn IdentityStore) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let mut late = self.late.lock().unwrap_or_else(PoisonError::into_inner);
        // A kept identity is old after this call.
        late.collect();
        late.kept.remove(recipient);
        self.limited(call).unwrap_or_else(|_late| {
            tracing::warn!(
                "the keychain did not answer within {} seconds; the item may or may not be {change}",
                self.limit.as_secs()
            );
            Err(StoreError::NoAnswer {
                secs: self.limit.as_secs(),
                change,
            })
        })
    }
}

impl IdentityStore for TimedStore {
    fn supported(&self) -> bool {
        self.inner.supported()
    }

    fn get(&self, recipient: &str) -> Item {
        // Held across the wait: reads go one at a time, so two prompts
        // do not open at once.
        let mut late = self.late.lock().unwrap_or_else(PoisonError::into_inner);
        late.collect();
        if let Some(identity) = late.kept.remove(recipient) {
            tracing::debug!("keychain read for {recipient}: the answer of a late read");
            return Ok(Some(identity));
        }
        if late.reads.iter().any(|read| read.recipient == recipient) {
            tracing::debug!("keychain read for {recipient} not started: its earlier read waits");
            return Err(self.timed_out());
        }
        if late.reads.iter().any(|read| read.quiet) {
            tracing::debug!("keychain read for {recipient} not started: a quiet read also waits");
            return Err(self.busy());
        }
        // A dialog is open for another recipient: do not open a second.
        let quiet = !late.reads.is_empty();
        match self.read(recipient, quiet) {
            // With prompts off, "cannot answer" means "needs a question".
            Ok(Err(StoreError::Unavailable(reason))) if quiet => {
                tracing::debug!("quiet keychain read for {recipient}: {reason}");
                Err(self.busy())
            }
            Ok(item) => item,
            Err(answer) => {
                tracing::warn!(
                    "the keychain did not answer within {} seconds for {recipient}{}; \
                     a keychain dialog can be open on the Mac's screen",
                    self.limit.as_secs(),
                    if quiet { " (prompts off)" } else { "" }
                );
                late.reads.push(LateRead {
                    recipient: recipient.to_string(),
                    quiet,
                    answer,
                });
                Err(if quiet { self.busy() } else { self.timed_out() })
            }
        }
    }

    fn set(&self, recipient: &str, identity: &str, label: &str) -> Result<(), StoreError> {
        let (owned, label) = (recipient.to_string(), label.to_string());
        let identity = Zeroizing::new(identity.to_string());
        self.change(recipient, "stored", move |inner| {
            inner.set(&owned, identity.as_str(), &label)
        })
    }

    fn list(&self) -> Result<Vec<StoredItem>, StoreError> {
        self.inner.list()
    }

    fn delete(&self, recipient: &str) -> Result<bool, StoreError> {
        let owned = recipient.to_string();
        self.change(recipient, "deleted", move |inner| inner.delete(&owned))
    }
}

/// A store that holds nothing. Used on platforms without a keychain,
/// and by callers that must not touch the real one.
pub struct NoStore;

impl IdentityStore for NoStore {
    fn supported(&self) -> bool {
        false
    }
    fn get(&self, _recipient: &str) -> Result<Option<Zeroizing<String>>, StoreError> {
        Ok(None)
    }
    fn get_quiet(&self, _recipient: &str) -> Result<Option<Zeroizing<String>>, StoreError> {
        Ok(None)
    }
    fn set(&self, _recipient: &str, _identity: &str, _label: &str) -> Result<(), StoreError> {
        Err(StoreError::Unavailable(
            "the keychain is supported on macOS only".into(),
        ))
    }
    fn delete(&self, _recipient: &str) -> Result<bool, StoreError> {
        Ok(false)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use security_framework::base::Error;
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
        set_generic_password_options,
    };
    use security_framework::passwords_options::PasswordOptions;
    use zeroize::Zeroizing;

    use super::{IdentityStore, SERVICE, StoreError, StoredItem};

    // OSStatus values from <Security/SecBase.h>.
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    const ERR_SEC_USER_CANCELED: i32 = -128;
    const ERR_SEC_AUTH_FAILED: i32 = -25293;

    pub struct Keychain;

    /// A refusal on the access prompt stops identity resolution; every
    /// other failure lets it continue with the key files.
    ///
    /// Both codes below were observed on macOS with an ad-hoc signed
    /// binary that was not on the item's access list:
    ///
    /// - `errSecUserCanceled` (-128): the user selected "Deny" on the
    ///   prompt. A refusal. yoink stopped and did not read a key file
    ///   that held the same identity.
    /// - `errSecAuthFailed` (-25293): macOS needed the user's permission
    ///   and could not ask, because prompts were turned off
    ///   ([`super::no_prompts`]). Nobody refused, so this is "cannot
    ///   answer", and resolution falls through to the key files. yoink
    ///   turns prompts off in an SSH session, so this is the code an
    ///   SSH session gets for an item that needs a question.
    ///
    /// Every other code also means the store cannot answer.
    fn classify(err: Error, recipient: &str) -> StoreError {
        tracing::debug!(
            "keychain error for {recipient}: {err} (OSStatus {})",
            err.code()
        );
        match err.code() {
            ERR_SEC_USER_CANCELED => StoreError::Denied {
                recipient: recipient.to_string(),
            },
            ERR_SEC_AUTH_FAILED => StoreError::Unavailable(
                "macOS needs your permission for this item and could not ask".into(),
            ),
            code => StoreError::Unavailable(format!("{err} (OSStatus {code})")),
        }
    }

    impl IdentityStore for Keychain {
        fn supported(&self) -> bool {
            true
        }

        fn get(&self, recipient: &str) -> Result<Option<Zeroizing<String>>, StoreError> {
            match get_generic_password(SERVICE, recipient) {
                Ok(bytes) => {
                    // An item that is not UTF-8 is not an identity. Hand
                    // it on as text anyway: the caller then skips this
                    // one item, the same way it skips an item that
                    // holds a different identity, and still asks for
                    // the other recipients.
                    let bytes = Zeroizing::new(bytes);
                    let text = Zeroizing::new(String::from_utf8_lossy(&bytes).into_owned());
                    Ok(Some(Zeroizing::new(text.trim().to_string())))
                }
                Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
                Err(e) => Err(classify(e, recipient)),
            }
        }

        fn set(&self, recipient: &str, identity: &str, label: &str) -> Result<(), StoreError> {
            // First a labelled write: it adds a new item with its name,
            // or updates an item that carries this same name.
            let mut options = PasswordOptions::new_generic_password(SERVICE, recipient);
            options.set_label(label);
            let labelled = set_generic_password_options(identity.as_bytes(), options);
            let result = match labelled {
                // The item exists under another name. The library's
                // update reuses the whole query, name included, so it
                // found nothing. Update by service and account only;
                // the item keeps the name it has.
                Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => {
                    set_generic_password(SERVICE, recipient, identity.as_bytes())
                }
                other => other,
            };
            result.map_err(|e| classify(e, recipient))
        }

        fn list(&self) -> Result<Vec<StoredItem>, StoreError> {
            // Attributes only (`load_data` stays off): names and
            // accounts are not protected by the item's access list.
            let found = ItemSearchOptions::new()
                .class(ItemClass::generic_password())
                .service(SERVICE)
                .load_attributes(true)
                .limit(Limit::All)
                .search();
            let results = match found {
                Ok(results) => results,
                Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => return Ok(Vec::new()),
                Err(e) => return Err(classify(e, "the yoink items")),
            };
            let mut items: Vec<StoredItem> = results
                .iter()
                .filter_map(security_framework::item::SearchResult::simplify_dict)
                .filter_map(|attrs| {
                    Some(StoredItem {
                        recipient: attrs.get("acct")?.clone(),
                        label: attrs.get("labl").cloned().unwrap_or_default(),
                    })
                })
                .collect();
            items.sort_by(|a, b| (&a.label, &a.recipient).cmp(&(&b.label, &b.recipient)));
            Ok(items)
        }

        fn delete(&self, recipient: &str) -> Result<bool, StoreError> {
            match delete_generic_password(SERVICE, recipient) {
                Ok(()) => Ok(true),
                Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(false),
                Err(e) => Err(classify(e, recipient)),
            }
        }
    }
}

/// An in-memory store for tests.
#[cfg(test)]
pub(crate) mod fake {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use zeroize::Zeroizing;

    use super::{IdentityStore, StoreError};

    #[derive(Default)]
    pub(crate) struct FakeStore {
        pub(crate) items: Mutex<BTreeMap<String, String>>,
        /// When set, every `get` fails with this error.
        pub(crate) fail: Option<StoreError>,
        /// When set, every `get` sleeps this long first: a prompt that
        /// nobody answers.
        pub(crate) delay: Option<std::time::Duration>,
        /// When set, only a `get` for this recipient sleeps.
        pub(crate) slow: Option<&'static str>,
        /// How many `get` calls began, quiet ones included.
        pub(crate) gets: std::sync::atomic::AtomicUsize,
        /// How many `get_quiet` calls began.
        pub(crate) quiet_gets: std::sync::atomic::AtomicUsize,
        /// Every item needs a question, so a quiet read cannot get it.
        pub(crate) needs_prompt: bool,
        /// When set, every `set` and `delete` sleeps this long first.
        pub(crate) write_delay: Option<std::time::Duration>,
    }

    impl FakeStore {
        pub(crate) fn with(recipient: &str, identity: &str) -> Self {
            let store = Self::default();
            store
                .items
                .lock()
                .unwrap()
                .insert(recipient.into(), identity.into());
            store
        }
    }

    impl IdentityStore for FakeStore {
        fn supported(&self) -> bool {
            true
        }
        fn get(&self, recipient: &str) -> Result<Option<Zeroizing<String>>, StoreError> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(delay) = self.delay
                && self.slow.is_none_or(|slow| slow == recipient)
            {
                std::thread::sleep(delay);
            }
            if let Some(err) = &self.fail {
                return Err(match err {
                    StoreError::Denied { .. } => StoreError::Denied {
                        recipient: recipient.into(),
                    },
                    other => other.clone(),
                });
            }
            Ok(self
                .items
                .lock()
                .unwrap()
                .get(recipient)
                .cloned()
                .map(Zeroizing::new))
        }
        /// Never turns the real prompts off.
        fn get_quiet(&self, recipient: &str) -> Result<Option<Zeroizing<String>>, StoreError> {
            self.quiet_gets
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.needs_prompt {
                self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Err(StoreError::Unavailable("needs a question".into()));
            }
            self.get(recipient)
        }
        fn set(&self, recipient: &str, identity: &str, _label: &str) -> Result<(), StoreError> {
            if let Some(delay) = self.write_delay {
                std::thread::sleep(delay);
            }
            self.items
                .lock()
                .unwrap()
                .insert(recipient.into(), identity.into());
            Ok(())
        }
        fn delete(&self, recipient: &str) -> Result<bool, StoreError> {
            if let Some(delay) = self.write_delay {
                std::thread::sleep(delay);
            }
            Ok(self.items.lock().unwrap().remove(recipient).is_some())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_names_ssh_only_in_an_ssh_session() {
        assert!(advice_for(true).contains("SSH session"));
        assert!(advice_for(true).contains("YOINK_AGE_KEY"));
        assert!(!advice_for(false).contains("SSH"));
        assert!(advice_for(false).contains("unlock the keychain"));
    }

    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use fake::FakeStore;

    /// A store that lives for the whole test binary, as the read thread
    /// of [`TimedStore`] needs.
    fn leaked(store: FakeStore) -> &'static FakeStore {
        Box::leak(Box::new(store))
    }

    #[test]
    fn a_fast_read_returns_its_answer() {
        let inner = leaked(FakeStore::with("age1a", "AGE-SECRET-KEY-1X"));
        let store = TimedStore::new(inner, Duration::from_secs(5));
        let item = store.get("age1a").unwrap().unwrap();
        assert_eq!(item.as_str(), "AGE-SECRET-KEY-1X");
        assert!(store.get("age1none").unwrap().is_none());
        // Errors from the store come through as they are.
        let denied = leaked(FakeStore {
            fail: Some(StoreError::Denied {
                recipient: String::new(),
            }),
            ..FakeStore::default()
        });
        let store = TimedStore::new(denied, Duration::from_secs(5));
        assert!(matches!(
            store.get("age1a"),
            Err(StoreError::Denied { recipient }) if recipient == "age1a"
        ));
    }

    #[test]
    fn a_slow_read_times_out() {
        let inner = leaked(FakeStore {
            delay: Some(Duration::from_secs(2)),
            ..FakeStore::with("age1a", "AGE-SECRET-KEY-1X")
        });
        let store = TimedStore::new(inner, Duration::from_millis(20));
        let started = std::time::Instant::now();
        let err = store.get("age1a").unwrap_err();
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "waited past the limit"
        );
        assert_eq!(err, StoreError::TimedOut { secs: 0 });
        assert_eq!(
            err.to_string(),
            "the keychain did not answer within 0 seconds"
        );
    }

    /// True when `cond` holds within a few seconds. Read threads start
    /// late on a busy machine, so a test waits for them, not a fixed time.
    fn eventually(cond: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    /// How long the slow read of [`one_slow_recipient`] sleeps. Five
    /// times its limit, which is long enough for a fast read on a busy
    /// machine.
    const SLOW: Duration = Duration::from_millis(1500);

    /// A fake where a read of `age1slow` waits on a prompt nobody
    /// answers, and `age1fast` is a plain item.
    fn one_slow_recipient(needs_prompt: bool) -> (&'static FakeStore, TimedStore) {
        let inner = leaked(FakeStore {
            delay: Some(SLOW),
            slow: Some("age1slow"),
            needs_prompt,
            ..FakeStore::with("age1fast", "AGE-SECRET-KEY-1F")
        });
        (inner, TimedStore::new(inner, SLOW / 5))
    }

    /// While a read that passed the limit still waits on its prompt, a
    /// new read of that recipient does not start a second one. When the
    /// old read is done, a new read asks again: the late answer was no
    /// identity, so it is not kept.
    #[test]
    fn a_late_read_blocks_new_reads_of_its_recipient_until_it_returns() {
        // `age1slow` has no item: the late answer is "no item".
        let (inner, store) = one_slow_recipient(false);
        let gets = || inner.gets.load(Ordering::SeqCst);
        assert!(matches!(
            store.get("age1slow"),
            Err(StoreError::TimedOut { .. })
        ));
        assert!(eventually(|| gets() == 1));
        assert!(matches!(
            store.get("age1slow"),
            Err(StoreError::TimedOut { .. })
        ));
        assert_eq!(gets(), 1, "a second read started");

        // The first read returns. A new read starts; it times out too,
        // because the fake still sleeps, but it did start.
        std::thread::sleep(SLOW);
        assert!(matches!(
            store.get("age1slow"),
            Err(StoreError::TimedOut { .. })
        ));
        assert!(eventually(|| gets() == 2));
        assert_eq!(inner.quiet_gets.load(Ordering::SeqCst), 0);
    }

    /// A late identity (the person selected "Allow" after the limit) is
    /// kept for the next read of its recipient, so a retry does not
    /// prompt again. It is handed out one time. A write of the item
    /// makes it old, so it is dropped.
    #[test]
    fn a_late_identity_is_kept_for_the_next_read() {
        let inner = leaked(FakeStore {
            delay: Some(SLOW),
            slow: Some("age1slow"),
            ..FakeStore::with("age1slow", "AGE-SECRET-KEY-1S")
        });
        // Long enough for the fast write below.
        let store = TimedStore::new(inner, SLOW / 5);
        let gets = || inner.gets.load(Ordering::SeqCst);
        assert!(matches!(
            store.get("age1slow"),
            Err(StoreError::TimedOut { .. })
        ));
        std::thread::sleep(SLOW);
        let item = store.get("age1slow").unwrap().unwrap();
        assert_eq!(item.as_str(), "AGE-SECRET-KEY-1S");
        assert_eq!(gets(), 1, "the late answer was not used");
        // Handed out one time: the next read asks the keychain.
        assert!(matches!(
            store.get("age1slow"),
            Err(StoreError::TimedOut { .. })
        ));
        assert!(eventually(|| gets() == 2));

        // The second late read returns an identity, then a write of the
        // item comes first: the kept identity is dropped.
        std::thread::sleep(SLOW);
        store
            .set("age1slow", "AGE-SECRET-KEY-1NEW", "label")
            .unwrap();
        assert!(matches!(
            store.get("age1slow"),
            Err(StoreError::TimedOut { .. })
        ));
        assert!(eventually(|| gets() == 3));
    }

    /// While one recipient's read waits on its prompt, another recipient
    /// is still read, but with prompts off: no second dialog opens.
    #[test]
    fn while_a_late_read_waits_another_recipient_is_read_quietly() {
        let (inner, store) = one_slow_recipient(false);
        assert!(matches!(
            store.get("age1slow"),
            Err(StoreError::TimedOut { .. })
        ));
        let item = store.get("age1fast").unwrap().unwrap();
        assert_eq!(item.as_str(), "AGE-SECRET-KEY-1F");
        assert!(store.get("age1none").unwrap().is_none());
        assert_eq!(inner.quiet_gets.load(Ordering::SeqCst), 2);
    }

    /// An item that needs a question cannot be read with prompts off.
    /// That is no answer about the item: the store says busy.
    #[test]
    fn a_quiet_read_that_needs_a_question_is_busy() {
        let (inner, store) = one_slow_recipient(true);
        assert!(matches!(
            store.get("age1slow"),
            Err(StoreError::TimedOut { .. })
        ));
        assert_eq!(store.get("age1fast"), Err(StoreError::Busy { secs: 0 }));
        assert_eq!(inner.quiet_gets.load(Ordering::SeqCst), 1);
    }

    /// If a quiet read also waits (the keychain answers nothing while
    /// the dialog is open), it stops at the limit too, and each new read
    /// is busy at once. One run waits at most two limits.
    #[test]
    fn a_quiet_read_that_also_waits_makes_new_reads_busy_at_once() {
        let inner = leaked(FakeStore {
            delay: Some(Duration::from_millis(400)),
            ..FakeStore::default()
        });
        let store = TimedStore::new(inner, Duration::from_millis(50));
        let gets = || inner.gets.load(Ordering::SeqCst);
        assert!(matches!(
            store.get("age1a"),
            Err(StoreError::TimedOut { .. })
        ));
        assert!(matches!(store.get("age1b"), Err(StoreError::Busy { .. })));
        assert!(eventually(|| gets() == 2));
        let started = std::time::Instant::now();
        assert!(matches!(store.get("age1c"), Err(StoreError::Busy { .. })));
        assert!(
            started.elapsed() < Duration::from_millis(45),
            "waited again"
        );
        assert_eq!(gets(), 2, "a third read started");
    }

    /// A write that waits on a dialog stops at the limit. The error says
    /// that the item may or may not have changed, and how to check. The
    /// write can complete later, as here.
    #[test]
    fn a_slow_write_or_delete_stops_at_the_limit() {
        let inner = leaked(FakeStore {
            write_delay: Some(Duration::from_millis(400)),
            ..FakeStore::with("age1old", "AGE-SECRET-KEY-1O")
        });
        let store = TimedStore::new(inner, Duration::from_millis(50));
        let err = store
            .set("age1new", "AGE-SECRET-KEY-1N", "label")
            .unwrap_err();
        assert_eq!(
            err,
            StoreError::NoAnswer {
                secs: 0,
                change: "stored"
            }
        );
        let text = err.to_string();
        assert!(text.contains("may or may not be stored"), "{text}");
        assert!(text.contains("yoink secrets key list --all"), "{text}");
        assert!(matches!(
            store.delete("age1old"),
            Err(StoreError::NoAnswer {
                change: "deleted",
                ..
            })
        ));
        let has = |r: &str| inner.items.lock().unwrap().contains_key(r);
        assert!(eventually(|| has("age1new") && !has("age1old")));

        // A fast write still works.
        let fast = leaked(FakeStore::default());
        let store = TimedStore::new(fast, Duration::from_secs(5));
        store.set("age1a", "AGE-SECRET-KEY-1A", "label").unwrap();
        assert!(store.delete("age1a").unwrap());
        assert!(!store.delete("age1a").unwrap());
    }

    /// Guards nest: a whole run over SSH holds one, and `key list` takes
    /// a second. The inner one must not turn prompts back on.
    #[test]
    fn no_prompts_guards_nest() {
        let outer = no_prompts();
        let inner = no_prompts();
        assert_eq!(outer.active(), inner.active());
        drop(inner);
        // The outer guard still holds prompts off.
        assert_eq!(prompts_off(), outer.active());
        #[cfg(target_os = "macos")]
        if outer.active() {
            use security_framework::os::macos::keychain::SecKeychain;
            assert_eq!(SecKeychain::user_interaction_allowed().ok(), Some(false));
        }
    }
}
