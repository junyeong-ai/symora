//! The identifiers a text spells, kept small enough to hold for every file of a tree.

use super::ast::is_identifier_char;
use super::hash_content;

/// The identifiers of a text as their hashes, in order: one it does not spell may be taken
/// for another that it does, and none is missed.
#[derive(Default)]
pub struct Spelled(Box<[u32]>);

impl Spelled {
    pub fn of(text: &str) -> Self {
        let mut hashes: Vec<u32> = hashes_of(text).collect();
        hashes.sort_unstable();
        hashes.dedup();
        Self(hashes.into())
    }

    pub fn may_hold(&self, name: &str) -> bool {
        hashes_of(name).all(|hash| self.0.binary_search(&hash).is_ok())
    }
}

fn hashes_of(text: &str) -> impl Iterator<Item = u32> {
    let words = text.split(|c| !is_identifier_char(c));
    (words.filter(|word| !word.is_empty())).map(|word| hash_content(word) as u32)
}
