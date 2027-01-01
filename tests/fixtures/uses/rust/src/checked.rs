use crate::core::{total, Item}; // =total =Item

pub fn check() -> i32 { // >total
    total(&[1]) + Item::new(1).price // =total =Item =new =price
}
