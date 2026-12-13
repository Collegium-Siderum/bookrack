// SPDX-License-Identifier: Apache-2.0

//! What a store on disk is found to be when it is probed through its
//! read-only door.

use std::path::Path;

/// What probing one store found: nothing at its path, a store that
/// opened, or something at its path that did not open.
///
/// The three states are the judgement every reader of a store's
/// health shares; how a surface words each state is its own. A store
/// that is absent is not a failure, and one that exists but does not
/// open is never reported as absent.
#[derive(Debug)]
pub enum StoreHealth<T, E> {
    /// Nothing exists at the store's path.
    Absent,
    /// The store opened; the payload is what opening it produced.
    Healthy(T),
    /// Something exists at the store's path, and opening it failed.
    Unreadable(E),
}

impl<T, E> StoreHealth<T, E> {
    /// Probe the store at `path`: [`StoreHealth::Absent`] when nothing
    /// exists there, otherwise what `open` makes of it. `open` is not
    /// called for an absent path, so a probe never brings a store into
    /// existence.
    pub fn probe(path: &Path, open: impl FnOnce(&Path) -> Result<T, E>) -> Self {
        if !path.exists() {
            return Self::Absent;
        }
        match open(path) {
            Ok(store) => Self::Healthy(store),
            Err(e) => Self::Unreadable(e),
        }
    }

    /// Whether nothing exists at the store's path.
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    /// Map the payload of a healthy store, keeping the other states.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> StoreHealth<U, E> {
        match self {
            Self::Absent => StoreHealth::Absent,
            Self::Healthy(store) => StoreHealth::Healthy(f(store)),
            Self::Unreadable(e) => StoreHealth::Unreadable(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_path_is_absent_and_is_never_opened() {
        let dir = tempfile::tempdir().expect("tempdir");
        let health: StoreHealth<(), ()> =
            StoreHealth::probe(&dir.path().join("missing.db"), |_| {
                panic!("an absent store was opened")
            });
        assert!(health.is_absent());
    }

    #[test]
    fn a_present_path_is_healthy_or_unreadable_by_what_opening_it_gives() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("store.db");
        std::fs::write(&path, b"x").expect("write store");

        let healthy: StoreHealth<u8, String> = StoreHealth::probe(&path, |p| {
            assert_eq!(p, path, "the probe opens the path it was given");
            Ok(7)
        });
        assert!(matches!(healthy, StoreHealth::Healthy(7)), "{healthy:?}");

        let unreadable: StoreHealth<u8, String> =
            StoreHealth::probe(&path, |_| Err("refused".to_string()));
        assert!(
            matches!(&unreadable, StoreHealth::Unreadable(e) if e == "refused"),
            "{unreadable:?}"
        );
        assert!(!unreadable.is_absent());
    }

    #[test]
    fn map_changes_the_payload_and_keeps_the_other_states() {
        let healthy: StoreHealth<u8, &str> = StoreHealth::Healthy(2);
        assert!(matches!(healthy.map(|n| n * 3), StoreHealth::Healthy(6)));
        let absent: StoreHealth<u8, &str> = StoreHealth::Absent;
        assert!(absent.map(|n| n * 3).is_absent());
        let unreadable: StoreHealth<u8, &str> = StoreHealth::Unreadable("no");
        assert!(matches!(
            unreadable.map(|n| n * 3),
            StoreHealth::Unreadable("no")
        ));
    }
}
