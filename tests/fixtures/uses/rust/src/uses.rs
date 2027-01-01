use crate::core::Color::{self, *}; // =Color
use crate::core::{self as engine, total as spread, Item, Kinded, Saver, LIMIT as MAX, NAME}; // =total =Item =Saver =LIMIT =NAME
use crate::core::Money; // =Money
use crate::{grand_total, Thing}; // @total @Item

pub fn all(s: &dyn Saver, g: &impl Saver) -> i32 { // =Saver >total >sum
    let it = Item::new(1); // =Item =new
    let th = Thing { price: 2, tag: 0 }; // @Item =price
    let Item { price, .. } = it.clone(); // =Item =price
    let Item { price: p, .. } = th; // =Item =price
    let f = Item::cost; // =Item =cost
    let m: Money = MAX; // =Money @LIMIT
    println!("{}", spread(&[1])); // @total
    println!("{}", engine::total(&[1])); // =total
    println!("{price} {p} {m} {NAME}"); // =NAME -price
    let v = vec![crate::total(&[1]), grand_total(&[1])]; // =total
    let _ = v.iter().map(|_| crate::prelude::total(&[1])).sum::<i32>(); // =total -sum
    let c = Color::Red; // =Color =Red
    match c {
        Red => 1, // =Red
        Rgb { r } => r, // =Rgb =r
        Gray(n) => n, // =Gray
    };
    let _ = Color::Rgb { r: 1 }; // =Color =Rgb =r
    let _ = crate::sum!(1, 2); // =sum
    let _ = <Item as Saver>::save(&it); // =Item =Saver =Item.save =save
    let _ = Saver::save(&it); // =Saver =save =Item.save
    let _ = <Item as Kinded>::KIND + Item::FREE; // =Item =FREE =KIND
    f(&it) + s.save() + g.twice() + it.save() // =save =twice =Item.save
}

fn generic<T: Saver + Kinded>(t: T) -> i32 { // =Saver !generic
    t.save() + T::KIND // =save =KIND +Item.save
}

pub fn closures() -> i32 { // >total
    #[cfg(windows)]
    crate::core::total(&[3]); // =total
    #[cfg(windows)]
    Item::new(3).cost(); // =Item ~new ~cost
    let add = |x: i32| x + total_of(x); // =total_of
    generic(Item::new(add(1))) // =generic =Item =new
}

fn total_of(x: i32) -> i32 { // !total_of
    x
}

fn gray() -> Color { // =Color >Gray
    Color::Gray(total_of(1)) // =Color =Gray =total_of
}

#[cfg(feature = "extra")]
pub fn gated() -> i32 { // >total
    crate::core::total(&[1]) // =total
}

#[cfg(windows)]
pub fn windows() -> i32 { // >total
    crate::core::total(&[2]) + Item::new(2).cost() // =total =Item ~new ~cost
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn t() { // >total
        assert_eq!(crate::core::total(&[]), 0); // =total
        assert_eq!(total_of(1), 1); // =total_of
    }
}
