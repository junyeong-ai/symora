use std::fmt;

pub const LIMIT: i32 = 10; // !LIMIT
pub static NAME: &str = "n"; // !NAME

/// Adds up. See [`Item::cost`] and [`LIMIT`]. // ?cost ?LIMIT ?Item
pub fn total(items: &[i32]) -> i32 { // !total
    items.len() as i32 + LIMIT - LIMIT // =LIMIT
}

#[derive(Clone, Debug, Default)]
pub struct Item { // !Item
    pub price: i32, // !price
    pub tag: u8,
}

impl Item { // =Item
    pub const FREE: i32 = 0; // !FREE

    pub fn new(price: i32) -> Self { // !new @Item +price
        Self { price, tag: 0 } // =price @Item
    }

    pub fn cost(&self) -> i32 { // !cost
        self.price // =price
    }
}

pub trait Saver { // !Saver
    fn save(&self) -> i32; // !save +Item.save
    fn twice(&self) -> i32 { // !twice
        self.save() * 2 // =save +Item.save
    }
}

pub trait Kinded {
    const KIND: i32; // !KIND
}

impl Kinded for Item { // =Item
    const KIND: i32 = 1; // =KIND
}

impl Saver for Item { // =Saver =Item <Saver
    fn save(&self) -> i32 { // !Item.save =save <save
        self.cost() // =cost
    }
}

impl fmt::Display for Item { // =Item
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.price) // =price
    }
}

pub enum Color { // !Color
    Red, // !Red
    Rgb { r: i32 }, // !Rgb !r
    Gray(i32), // !Gray
}

#[macro_export]
macro_rules! sum { // !sum
    ($($x:expr),*) => { $crate::core::total(&[$($x),*]) }; // ~total
}

pub type Money = i32; // !Money
