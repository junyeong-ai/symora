pub mod core;
pub mod uses;
#[path = "odd/named.rs"] // -odd
pub mod named;
#[cfg(debug_assertions)]
mod checked;
#[cfg(windows)]
mod elsewhere;
pub use crate::core::total; // =total
pub use crate::core::total as grand_total; // =total
pub use crate::core::Item as Thing; // =Item
pub mod prelude {
    pub use crate::core::*;
}
