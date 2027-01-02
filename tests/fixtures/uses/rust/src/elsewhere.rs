use crate::core::{total, Item}; // ~total ~Item

pub fn here() -> i32 {
    total(&[1]) + Item::new(1).cost() // ~total ~Item ~new ~cost
}

fn unbuilt() -> i32 { // ^unbuilt
    1
}

pub fn there() -> i32 {
    unbuilt() // ~unbuilt
}
