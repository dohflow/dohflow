//! Check a directory entry and keep its handle. On Unix, the held handle pins
//! the device and file number for comparison; elsewhere only the entry kind is
//! checked. A check is not atomic with later path use and cannot see a change
//! that comes and goes between checks. It checks the named entry, not every
//! path component above a top-level value. Flush uses the held handle; it
//! neither checks the entry nor proves that the path still names that handle.

use std::fmt;
use std::fs::{self, File};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{self, Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::DbError;

/// Why a directory check refused a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The entry is not a directory.
    NotADirectory,
    /// A required filesystem operation failed.
    LookFailed,
    /// The checked entry disappeared or no longer matches.
    Changed,
    /// The requested name is not a single normal component.
    BadName,
}

/// A directory refusal without path or filesystem error details.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Refused {
    /// The path-free reason for the refusal.
    pub reason: Refusal,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.reason {
            Refusal::NotADirectory => "not a directory",
            Refusal::LookFailed => "directory check failed",
            Refusal::Changed => "directory changed",
            Refusal::BadName => "not a single directory entry name",
        })
    }
}

impl std::error::Error for Refused {}

impl Refused {
    fn new(reason: Refusal) -> Self {
        Self { reason }
    }

    fn into_io(self) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, self)
    }
}

impl From<Refused> for DbError {
    fn from(refused: Refused) -> Self {
        Self::Io(refused.into_io())
    }
}

/// Extract a directory refusal from an I/O-shaped worker error.
pub fn refusal_of(error: &DbError) -> Option<Refusal> {
    let DbError::Io(error) = error else {
        return None;
    };
    error.get_ref()?.downcast_ref::<Refused>().map(|e| e.reason)
}

/// The result of inspecting an entry that did not refuse the check.
pub enum Look {
    /// The entry was not found.
    Missing,
    /// The entry was checked and its handle is held.
    Owned(OwnedDir),
}

/// A checked directory. Clones share the held handle and refusal latch.
#[derive(Clone)]
pub struct OwnedDir(Arc<Inner>);

struct Inner {
    path: PathBuf,
    handle: File,
    #[cfg(unix)]
    identity: (u64, u64),
    latch: Mutex<Option<Refusal>>,
    parent: Option<OwnedDir>,
}

#[cfg(unix)]
fn identity(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// Inspect an entry and keep its handle if it is a directory.
pub fn look(dir: &Path) -> Result<Look, Refused> {
    #[cfg(test)]
    {
        if let Some(reason) = simulate::answer() {
            return Err(Refused::new(reason));
        }
        simulate::ran_for_real();
    }
    look_entry(dir, None)
}

fn look_entry(dir: &Path, parent: Option<OwnedDir>) -> Result<Look, Refused> {
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Look::Missing),
        Err(_) => return Err(Refused::new(Refusal::LookFailed)),
    };
    if !metadata.is_dir() {
        return Err(Refused::new(Refusal::NotADirectory));
    }
    let handle = File::open(dir).map_err(|_| Refused::new(Refusal::LookFailed))?;
    #[cfg(unix)]
    let identity = {
        let expected = identity(&metadata);
        match handle.metadata() {
            Ok(held) if held.is_dir() && identity(&held) == expected => expected,
            _ => return Err(Refused::new(Refusal::Changed)),
        }
    };
    Ok(Look::Owned(OwnedDir(Arc::new(Inner {
        path: dir.to_path_buf(),
        handle,
        #[cfg(unix)]
        identity,
        latch: Mutex::new(None),
        parent,
    }))))
}

/// Check a directory, creating only its final component if missing.
pub fn ensure(dir: &Path) -> Result<OwnedDir, Refused> {
    ensure_entry(dir, || look(dir))
}

fn ensure_entry(
    dir: &Path,
    mut inspect: impl FnMut() -> Result<Look, Refused>,
) -> Result<OwnedDir, Refused> {
    match inspect()? {
        Look::Owned(owned) => return Ok(owned),
        Look::Missing => {}
    }
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(Refused::new(Refusal::LookFailed)),
    }
    match inspect()? {
        Look::Owned(owned) => Ok(owned),
        Look::Missing => Err(Refused::new(Refusal::Changed)),
    }
}

fn check_name(name: &str) -> Result<(), Refused> {
    let mut components = Path::new(name).components();
    if name.chars().any(path::is_separator)
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(Refused::new(Refusal::BadName));
    }
    Ok(())
}

impl OwnedDir {
    fn latch(&self, reason: Refusal) -> Refusal {
        *self.0.latch.lock().unwrap().get_or_insert(reason)
    }

    /// Return the nearest latched refusal, without inspecting the filesystem.
    pub fn refusal(&self) -> Option<Refusal> {
        let own = *self.0.latch.lock().unwrap();
        own.or_else(|| {
            let parent = self.0.parent.as_ref()?;
            parent.refusal().map(|reason| self.latch(reason))
        })
    }

    /// Check whether the entry still matches, latching any refusal.
    pub fn recheck(&self) -> Result<(), Refused> {
        #[cfg(test)]
        let simulated = simulate::answer();
        self.not_refused()?;
        #[cfg(test)]
        {
            if let Some(reason) = simulated {
                return Err(Refused::new(self.latch(reason)));
            }
            simulate::ran_for_real();
        }
        self.recheck_entry()
    }

    fn not_refused(&self) -> Result<(), Refused> {
        match self.refusal() {
            Some(reason) => Err(Refused::new(reason)),
            None => Ok(()),
        }
    }

    // Ancestors participate in the current check, not separate simulated checks.
    fn recheck_entry(&self) -> Result<(), Refused> {
        if let Some(parent) = &self.0.parent {
            parent
                .recheck_entry()
                .map_err(|err| Refused::new(self.latch(err.reason)))?;
        }
        let reason = match fs::symlink_metadata(&self.0.path) {
            Ok(entry) if entry.is_dir() && self.matches_identity(&entry) => return Ok(()),
            Ok(_) => Refusal::Changed,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Refusal::Changed,
            Err(_) => Refusal::LookFailed,
        };
        Err(Refused::new(self.latch(reason)))
    }

    #[cfg(unix)]
    fn matches_identity(&self, entry: &fs::Metadata) -> bool {
        identity(entry) == self.0.identity
    }

    #[cfg(not(unix))]
    fn matches_identity(&self, _entry: &fs::Metadata) -> bool {
        true
    }

    /// Recheck and return the directory path for one use.
    pub fn checked_path(&self) -> Result<PathBuf, Refused> {
        self.recheck()?;
        Ok(self.0.path.clone())
    }

    /// Validate a single name, recheck and return the joined path for one use.
    pub fn checked_join(&self, name: &str) -> Result<PathBuf, Refused> {
        check_name(name)?;
        self.recheck()?;
        Ok(self.0.path.join(name))
    }

    /// Check a child entry, retaining this value as its parent if owned.
    pub fn look_child(&self, name: &str) -> Result<Look, Refused> {
        check_name(name)?;
        self.look_child_entry(&self.0.path.join(name))
    }

    /// Check a child entry, creating only that level if missing.
    pub fn ensure_child(&self, name: &str) -> Result<OwnedDir, Refused> {
        check_name(name)?;
        let dir = self.0.path.join(name);
        ensure_entry(&dir, || self.look_child_entry(&dir))
    }

    fn look_child_entry(&self, dir: &Path) -> Result<Look, Refused> {
        #[cfg(test)]
        let simulated = simulate::answer();
        self.not_refused()?;
        #[cfg(test)]
        {
            // The simulated answer is for the lookup, not a refusal of an
            // existing child value or an observation of a changed parent.
            if let Some(reason) = simulated {
                return Err(Refused { reason });
            }
            simulate::ran_for_real();
        }
        self.recheck_entry()?;
        look_entry(dir, Some(self.clone()))
    }

    /// Sync the held handle unless this directory or an ancestor has refused.
    /// This does not inspect or reopen the path.
    pub fn flush(&self) -> io::Result<()> {
        self.not_refused().map_err(Refused::into_io)?;
        self.0.handle.sync_all()
    }
}

#[cfg(test)]
pub(crate) mod simulate {
    use super::Refusal;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct State {
        checks: usize,
        real_checks: usize,
        marks: HashMap<&'static str, usize>,
        refusal: Option<Staged>,
    }

    struct Staged {
        passes: usize,
        reason: Refusal,
        hook: Option<Box<dyn FnOnce()>>,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    struct Restore(Option<State>);

    impl Drop for Restore {
        fn drop(&mut self) {
            // Drop the replaced state outside the borrow, including any hook
            // that was not reached.
            drop(STATE.replace(self.0.take()));
        }
    }

    fn with_state<T>(state: State, f: impl FnOnce() -> T) -> (T, usize) {
        let _restore = Restore(STATE.replace(Some(state)));
        let result = f();
        let checks = STATE.with_borrow(|slot| slot.as_ref().unwrap().checks);
        (result, checks)
    }

    pub(super) fn answer() -> Option<Refusal> {
        let (reason, hook) = STATE.with_borrow_mut(|slot| {
            let state = slot.as_mut()?;
            state.checks += 1;
            let checks = state.checks;
            let staged = state.refusal.as_mut()?;
            (checks > staged.passes).then(|| (staged.reason, staged.hook.take()))
        })?;
        // The hook may inspect the current marks or enter another simulation.
        if let Some(hook) = hook {
            hook();
        }
        Some(reason)
    }

    pub(super) fn ran_for_real() {
        STATE.with_borrow_mut(|slot| {
            if let Some(state) = slot.as_mut() {
                state.real_checks += 1;
            }
        });
    }

    pub(crate) fn refusing<T>(reason: Refusal, f: impl FnOnce() -> T) -> T {
        refusing_after(0, reason, || {}, f)
    }

    pub(crate) fn refusing_after<T>(
        passes: usize,
        reason: Refusal,
        at_refusal: impl FnOnce() + 'static,
        f: impl FnOnce() -> T,
    ) -> T {
        with_state(
            State {
                refusal: Some(Staged {
                    passes,
                    reason,
                    hook: Some(Box::new(at_refusal)),
                }),
                ..State::default()
            },
            f,
        )
        .0
    }

    pub(crate) fn counting<T>(f: impl FnOnce() -> T) -> (T, usize) {
        with_state(State::default(), f)
    }

    pub(crate) fn mark(label: &'static str) {
        STATE.with_borrow_mut(|slot| {
            if let Some(state) = slot.as_mut() {
                state.marks.insert(label, state.real_checks);
            }
        });
    }

    pub(crate) fn checks_since(label: &'static str) -> Option<usize> {
        STATE.with_borrow(|slot| {
            let state = slot.as_ref()?;
            Some(state.real_checks - *state.marks.get(label)?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use tempfile::{tempdir, TempDir};

    fn owned(found: Look) -> OwnedDir {
        match found {
            Look::Owned(dir) => dir,
            Look::Missing => panic!("expected an owned directory"),
        }
    }

    fn refused<T>(result: Result<T, Refused>, reason: Refusal) {
        assert_eq!(result.err().expect("expected refusal").reason, reason);
    }

    fn flush_refused(dir: &OwnedDir, reason: Refusal) {
        let error = dir.flush().expect_err("expected a latched refusal");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            error
                .get_ref()
                .and_then(|e| e.downcast_ref::<Refused>())
                .map(|e| e.reason),
            Some(reason)
        );
    }

    fn fixture() -> (TempDir, PathBuf, OwnedDir) {
        let root = tempdir().unwrap();
        let path = root.path().join("dir");
        let dir = ensure(&path).unwrap();
        (root, path, dir)
    }

    #[test]
    fn a_missing_entry_is_missing_and_nothing_is_created() {
        let root = tempdir().unwrap();
        let path = root.path().join("absent");
        assert!(matches!(look(&path).unwrap(), Look::Missing));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_real_directory_is_owned() {
        let root = tempdir().unwrap();
        assert!(matches!(look(root.path()).unwrap(), Look::Owned(_)));
    }

    #[test]
    fn an_owned_directory_with_files_is_owned_and_no_file_changes() {
        let root = tempdir().unwrap();
        let file = root.path().join("file");
        fs::write(&file, b"fixture").unwrap();
        assert!(matches!(look(root.path()).unwrap(), Look::Owned(_)));
        assert_eq!(fs::read(&file).unwrap().as_slice(), b"fixture");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_regular_file_at_the_name_is_refused_and_is_left_as_it_was() {
        let root = tempdir().unwrap();
        let path = root.path().join("file");
        fs::write(&path, b"fixture").unwrap();
        refused(look(&path), Refusal::NotADirectory);
        assert_eq!(fs::read(&path).unwrap().as_slice(), b"fixture");
    }

    #[test]
    fn a_look_that_fails_is_refused_and_never_missing() {
        let root = tempdir().unwrap();
        let file = root.path().join("file");
        fs::write(&file, b"fixture").unwrap();
        refused(look(&file.join("child")), Refusal::LookFailed);
    }

    #[test]
    fn ensure_creates_one_missing_directory_and_returns_it_owned() {
        let (root, path, dir) = fixture();
        assert_eq!(dir.checked_path().unwrap(), path);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn ensure_on_an_owned_directory_creates_nothing() {
        let (root, path, dir) = fixture();
        let (_, checks) = simulate::counting(|| ensure(&path).unwrap());
        assert_eq!(checks, 1);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        assert_eq!(fs::read_dir(path).unwrap().count(), 0);
        dir.recheck().unwrap();
    }

    #[test]
    fn ensure_refuses_a_regular_file_at_the_name_and_leaves_it() {
        let root = tempdir().unwrap();
        let path = root.path().join("file");
        fs::write(&path, b"fixture").unwrap();
        refused(ensure(&path), Refusal::NotADirectory);
        assert_eq!(fs::read(&path).unwrap().as_slice(), b"fixture");
    }

    #[test]
    fn ensure_does_not_create_a_missing_parent() {
        let root = tempdir().unwrap();
        refused(
            ensure(&root.path().join("absent/child")),
            Refusal::LookFailed,
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn recheck_passes_while_the_directory_stands_and_its_files_change() {
        let (_root, path, dir) = fixture();
        for bytes in [b"first".as_slice(), b"second".as_slice()] {
            fs::write(path.join("file"), bytes).unwrap();
            dir.recheck().unwrap();
        }
    }

    #[test]
    fn recheck_reports_changed_when_the_directory_is_removed() {
        let (root, path, dir) = fixture();
        // Remove the original name by moving the fixture, without deleting it.
        fs::rename(path, root.path().join("moved")).unwrap();
        refused(dir.recheck(), Refusal::Changed);
    }

    #[test]
    fn recheck_reports_changed_when_a_regular_file_takes_the_name() {
        let (root, path, dir) = fixture();
        fs::rename(&path, root.path().join("moved")).unwrap();
        fs::write(path, b"fixture").unwrap();
        refused(dir.recheck(), Refusal::Changed);
    }

    #[cfg(unix)]
    #[test]
    fn recheck_reports_changed_when_a_new_directory_takes_the_name() {
        let (root, path, dir) = fixture();
        fs::rename(&path, root.path().join("moved")).unwrap();
        fs::create_dir(path).unwrap();
        refused(dir.recheck(), Refusal::Changed);
    }

    #[cfg(unix)]
    #[test]
    fn recheck_passes_when_the_directory_is_moved_away_and_back() {
        let (root, path, dir) = fixture();
        let moved = root.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        fs::rename(moved, path).unwrap();
        dir.recheck().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn flush_reaches_the_held_directory_after_it_is_moved_away_and_fails_once_recheck_has_refused()
    {
        let (root, path, dir) = fixture();
        fs::rename(path, root.path().join("moved")).unwrap();
        dir.flush().unwrap();
        refused(dir.recheck(), Refusal::Changed);
        flush_refused(&dir, Refusal::Changed);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_recheck_latches_every_later_recheck_path_and_flush() {
        let (root, path, dir) = fixture();
        let clone = dir.clone();
        move_and_latch(&root, &path, &dir);
        refused(clone.recheck(), Refusal::Changed);
        refused(clone.checked_path(), Refusal::Changed);
        refused(clone.checked_join("file"), Refusal::Changed);
        flush_refused(&clone, Refusal::Changed);
    }

    #[cfg(unix)]
    fn move_and_latch(root: &TempDir, path: &Path, dir: &OwnedDir) {
        let moved = root.path().join("moved");
        fs::rename(path, &moved).unwrap();
        refused(dir.recheck(), Refusal::Changed);
        fs::rename(moved, path).unwrap();
    }

    #[test]
    fn ensure_child_creates_one_missing_level_under_an_owned_parent() {
        let (_root, path, dir) = fixture();
        let (child, checks) = simulate::counting(|| dir.ensure_child("child").unwrap());
        assert_eq!(checks, 2);
        assert_eq!(child.checked_path().unwrap(), path.join("child"));
        assert_eq!(fs::read_dir(path).unwrap().count(), 1);
    }

    #[test]
    fn ensure_child_on_an_owned_child_creates_nothing() {
        let (_root, path, dir) = fixture();
        fs::create_dir(path.join("child")).unwrap();
        let (child, checks) = simulate::counting(|| dir.ensure_child("child").unwrap());
        assert_eq!(checks, 1);
        assert_eq!(fs::read_dir(path).unwrap().count(), 1);
        let child_path = child.checked_path().unwrap();
        assert_eq!(fs::read_dir(child_path).unwrap().count(), 0);
    }

    #[test]
    fn a_regular_file_at_the_child_name_is_refused_and_is_left_as_it_was() {
        let (_root, path, dir) = fixture();
        let file = path.join("file");
        fs::write(&file, b"fixture").unwrap();
        refused(dir.look_child("file"), Refusal::NotADirectory);
        refused(dir.ensure_child("file"), Refusal::NotADirectory);
        assert_eq!(fs::read(&file).unwrap().as_slice(), b"fixture");
        assert_eq!(dir.refusal(), None);
    }

    #[test]
    fn look_child_on_a_missing_child_is_missing_and_nothing_is_created() {
        let (_root, path, dir) = fixture();
        assert!(matches!(dir.look_child("child").unwrap(), Look::Missing));
        assert_eq!(fs::read_dir(path).unwrap().count(), 0);
    }

    #[test]
    fn a_child_recheck_passes_while_both_levels_stand() {
        let (_root, _path, dir) = fixture();
        let child = dir.ensure_child("child").unwrap();
        let (_, checks) = simulate::counting(|| child.recheck().unwrap());
        assert_eq!(checks, 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_same_child_under_a_new_parent_is_changed() {
        let (root, path, dir) = fixture();
        let child = dir.ensure_child("child").unwrap();
        let moved = root.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        fs::create_dir(&path).unwrap();
        fs::rename(moved.join("child"), path.join("child")).unwrap();
        refused(child.recheck(), Refusal::Changed);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_keeps_its_parent_checked_after_the_parent_binding_is_dropped() {
        let (root, path, dir) = fixture();
        let child = dir.ensure_child("child").unwrap();
        drop(dir);
        child.recheck().unwrap();
        let moved = root.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        fs::create_dir(&path).unwrap();
        fs::rename(moved.join("child"), path.join("child")).unwrap();
        refused(child.recheck(), Refusal::Changed);
    }

    #[cfg(unix)]
    #[test]
    fn a_latched_parent_fails_its_child() {
        let (root, path, dir) = fixture();
        let child = dir.ensure_child("child").unwrap();
        move_and_latch(&root, &path, &dir);
        refused(child.recheck(), Refusal::Changed);
    }

    #[cfg(unix)]
    #[test]
    fn a_latched_parent_fails_a_child_flush_that_was_never_rechecked() {
        let (root, path, dir) = fixture();
        let child = dir.ensure_child("child").unwrap();
        move_and_latch(&root, &path, &dir);
        flush_refused(&child, Refusal::Changed);
    }

    #[cfg(unix)]
    #[test]
    fn a_latched_parent_fails_every_child_request_without_a_child_recheck() {
        fn first_request<T>(request: impl FnOnce(&OwnedDir) -> Result<T, Refused>) {
            let (root, path, dir) = fixture();
            let child = dir.ensure_child("child").unwrap();
            move_and_latch(&root, &path, &dir);
            refused(request(&child), Refusal::Changed);
            assert_eq!(fs::read_dir(path.join("child")).unwrap().count(), 0);
        }
        first_request(OwnedDir::checked_path);
        first_request(|child| child.checked_join("lower"));
        first_request(|child| child.look_child("lower"));
        first_request(|child| child.ensure_child("lower"));
    }

    #[cfg(unix)]
    #[test]
    fn a_latched_grandparent_fails_a_grandchild_flush() {
        let (root, path, dir) = fixture();
        let child = dir.ensure_child("child").unwrap();
        let grandchild = child.ensure_child("grandchild").unwrap();
        move_and_latch(&root, &path, &dir);
        flush_refused(&grandchild, Refusal::Changed);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_refusal_does_not_latch_its_parent() {
        let (root, path, dir) = fixture();
        let child = dir.ensure_child("child").unwrap();
        fs::rename(path.join("child"), root.path().join("moved")).unwrap();
        refused(child.recheck(), Refusal::Changed);
        dir.recheck().unwrap();
        assert_eq!(dir.checked_join("second").unwrap(), path.join("second"));
        dir.flush().unwrap();
        dir.ensure_child("second").unwrap().recheck().unwrap();
    }

    #[test]
    fn a_simulated_parent_refusal_fails_the_child_flush() {
        let (_root, path, dir) = fixture();
        fs::create_dir(path.join("child")).unwrap();
        let (_, passes) = simulate::counting(|| dir.look_child("child").unwrap());
        assert_eq!(passes, 1);
        let check = || {
            let child = owned(dir.look_child("child").unwrap());
            refused(dir.recheck(), Refusal::LookFailed);
            flush_refused(&child, Refusal::LookFailed);
        };
        simulate::refusing_after(passes, Refusal::LookFailed, || {}, check);
    }

    #[test]
    fn flush_makes_no_check() {
        let (_root, _path, dir) = fixture();
        let (_, checks) = simulate::counting(|| dir.flush());
        assert_eq!(checks, 0);
        let hook_ran = Rc::new(Cell::new(false));
        let seen = Rc::clone(&hook_ran);
        let check = || {
            let _ = dir.flush();
            assert!(!hook_ran.get());
            refused(dir.recheck(), Refusal::Changed);
            assert!(hook_ran.get());
        };
        simulate::refusing_after(0, Refusal::Changed, move || seen.set(true), check);
        let (_, checks) = simulate::counting(|| flush_refused(&dir, Refusal::Changed));
        assert_eq!(checks, 0);
    }

    #[test]
    fn refusal_reports_a_latch_of_the_value_or_of_any_value_above_it() {
        let (_root, _path, dir) = fixture();
        let child = dir.ensure_child("child").unwrap();
        let grandchild = child.ensure_child("grandchild").unwrap();
        assert_eq!(grandchild.refusal(), None);
        simulate::refusing(Refusal::LookFailed, || {
            refused(grandchild.recheck(), Refusal::LookFailed)
        });
        simulate::refusing(Refusal::Changed, || {
            refused(dir.recheck(), Refusal::Changed)
        });
        let (_, checks) = simulate::counting(|| {
            assert_eq!(dir.refusal(), Some(Refusal::Changed));
            assert_eq!(child.refusal(), Some(Refusal::Changed));
            assert_eq!(grandchild.refusal(), Some(Refusal::LookFailed));
        });
        assert_eq!(checks, 0);
    }

    #[test]
    fn checked_path_rechecks_at_every_call_and_fails_once_latched() {
        let (_root, path, dir) = fixture();
        let check = || {
            assert_eq!(dir.checked_path().unwrap(), path);
            refused(dir.checked_path(), Refusal::Changed);
        };
        simulate::refusing_after(1, Refusal::Changed, || {}, check);
        refused(dir.checked_path(), Refusal::Changed);
    }

    #[test]
    fn checked_join_returns_the_joined_path_while_the_directory_stands() {
        let (_root, path, dir) = fixture();
        assert_eq!(dir.checked_join("file").unwrap(), path.join("file"));
    }

    #[test]
    fn checked_join_rechecks_at_every_call() {
        let (_root, path, dir) = fixture();
        let check = || {
            assert_eq!(dir.checked_join("file").unwrap(), path.join("file"));
            refused(dir.checked_join("file"), Refusal::Changed);
        };
        simulate::refusing_after(1, Refusal::Changed, || {}, check);
        refused(dir.checked_join("file"), Refusal::Changed);
    }

    #[test]
    fn a_name_that_is_not_one_component_is_refused_without_a_look() {
        let (_root, path, dir) = fixture();
        let (_, checks) = simulate::counting(|| {
            for name in ["", ".", "..", "a/b", "a/", path.to_str().unwrap()] {
                refused(dir.checked_join(name), Refusal::BadName);
                refused(dir.look_child(name), Refusal::BadName);
                refused(dir.ensure_child(name), Refusal::BadName);
            }
        });
        assert_eq!(checks, 0);
        assert_eq!(fs::read_dir(path).unwrap().count(), 0);
    }

    #[test]
    fn a_simulated_refusal_overrides_an_owned_directory_and_ends_with_the_closure() {
        let root = tempdir().unwrap();
        simulate::refusing(Refusal::Changed, || {
            refused(look(root.path()), Refusal::Changed)
        });
        owned(look(root.path()).unwrap());
    }

    #[test]
    fn a_simulated_refusal_ends_when_the_closure_panics() {
        let root = tempdir().unwrap();
        let (_, count) = simulate::counting(|| {
            simulate::mark("outer");
            let result = std::panic::catch_unwind(|| {
                let check = || {
                    simulate::mark("inner");
                    let _ = look(root.path());
                };
                let hook = || panic!("fixture panic");
                simulate::refusing_after(0, Refusal::Changed, hook, check);
            });
            assert!(result.is_err());
            assert_eq!(simulate::checks_since("inner"), None);
            owned(look(root.path()).unwrap());
            assert_eq!(simulate::checks_since("outer"), Some(1));
        });
        assert_eq!(count, 1);
        assert_eq!(simulate::checks_since("outer"), None);
    }

    #[test]
    fn a_staged_refusal_passes_the_first_checks_and_refuses_every_later_one() {
        let root = tempdir().unwrap();
        let check = || {
            for _ in 0..2 {
                owned(look(root.path()).unwrap());
            }
            for _ in 0..2 {
                refused(look(root.path()), Refusal::Changed);
            }
        };
        simulate::refusing_after(2, Refusal::Changed, || {}, check);
    }

    #[test]
    fn a_staged_refusal_runs_its_hook_once_at_the_first_refused_check() {
        let root = tempdir().unwrap();
        let calls = Rc::new(Cell::new(0));
        let seen = Rc::clone(&calls);
        let hook = move || {
            assert_eq!(simulate::checks_since("ready"), Some(1));
            seen.set(seen.get() + 1);
        };
        let check = || {
            simulate::mark("ready");
            owned(look(root.path()).unwrap());
            assert_eq!(calls.get(), 0);
            refused(look(root.path()), Refusal::Changed);
            assert_eq!(calls.get(), 1);
            refused(look(root.path()), Refusal::Changed);
            assert_eq!(calls.get(), 1);
        };
        simulate::refusing_after(1, Refusal::Changed, hook, check);
    }

    #[test]
    fn a_staged_refusal_latches_the_value_it_refused() {
        let (_root, _path, dir) = fixture();
        let check = || {
            dir.recheck().unwrap();
            refused(dir.recheck(), Refusal::LookFailed);
        };
        simulate::refusing_after(1, Refusal::LookFailed, || {}, check);
        refused(dir.recheck(), Refusal::LookFailed);
    }

    #[test]
    fn counting_reports_the_checks_made() {
        let (_root, path, dir) = fixture();
        let (_, checks) = simulate::counting(|| {
            owned(look(&path).unwrap());
            dir.recheck().unwrap();
            dir.checked_path().unwrap();
            dir.checked_join("child").unwrap();
            dir.look_child("child").unwrap();
            dir.ensure_child("child").unwrap();
            ensure(&path.join("new")).unwrap();
        });
        assert_eq!(checks, 9);
    }

    #[test]
    fn a_mark_counts_the_checks_made_since_it() {
        let root = tempdir().unwrap();
        let check = || {
            owned(look(root.path()).unwrap());
            simulate::mark("ready");
            assert_eq!(simulate::checks_since("ready"), Some(0));
            owned(look(root.path()).unwrap());
            simulate::refusing(Refusal::LookFailed, || {
                assert_eq!(simulate::checks_since("ready"), None);
                refused(look(root.path()), Refusal::LookFailed);
            });
            refused(look(root.path()), Refusal::Changed);
            assert_eq!(simulate::checks_since("ready"), Some(1));
        };
        simulate::refusing_after(2, Refusal::Changed, || {}, check);
    }

    #[test]
    fn a_mark_outside_a_simulation_does_nothing_and_an_unpassed_mark_is_none() {
        let _root = tempdir().unwrap();
        simulate::mark("outside");
        simulate::counting(|| {
            assert_eq!(simulate::checks_since("outside"), None);
            assert_eq!(simulate::checks_since("unpassed"), None);
            simulate::mark("inside");
        });
        assert_eq!(simulate::checks_since("inside"), None);
    }

    #[test]
    fn the_refusal_becomes_an_io_shaped_db_error_and_is_read_back() {
        let _root = tempdir().unwrap();
        let error = DbError::from(Refused::new(Refusal::Changed));
        let DbError::Io(io_error) = &error else {
            panic!("expected I/O error")
        };
        assert_eq!(io_error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(refusal_of(&error), Some(Refusal::Changed));
        assert_eq!(
            refusal_of(&DbError::Io(io::ErrorKind::InvalidInput.into())),
            None
        );
    }

    #[test]
    fn the_refusal_text_names_no_path() {
        let root = tempdir().unwrap();
        let path = root.path().join("fixture-file");
        fs::write(&path, b"fixture").unwrap();
        let error = look(&path).err().unwrap();
        assert_eq!(error.to_string(), "not a directory");
        assert!(!DbError::from(error).to_string().contains("fixture-file"));
    }

    #[test]
    fn the_module_follows_no_link() {
        let _root = tempdir().unwrap();
        let source = include_str!("owned_dir.rs");
        let (production, _) = source.split_once("#[cfg(test)]\nmod tests {").unwrap();
        for forbidden in [
            "fs::metadata(",
            ".exists()",
            ".try_exists()",
            "canonicalize",
            "read_link",
            "create_dir_all",
            "read_dir",
            "remove_dir_all",
            "remove_file",
            "OpenOptions",
        ] {
            assert!(!production.contains(forbidden), "found {forbidden}");
        }
        for call in [".metadata()", "File::open(", "sync_all("] {
            assert_eq!(production.matches(call).count(), 1, "count of {call}");
        }
    }
}
