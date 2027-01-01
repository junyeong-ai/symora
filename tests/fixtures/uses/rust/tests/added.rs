use x::core::{total as extra, Item}; // =total =Item
#[test]
fn added() { // >total
    extra(&[9]); // @total
    Item::new(2).cost(); // =Item =new =cost
}
macro_rules! late { () => { x::core::total(&[1]) } } // ~total
