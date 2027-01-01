use x::core::{total, Item, Saver}; // =total =Item =Saver
#[test]
fn it() { // >total >sum
    total(&[1]); // =total
    x::grand_total(&[1]); // @total
    Item::new(1).save(); // =Item =new =Item.save =save
    x::sum!(1); // =sum
}
