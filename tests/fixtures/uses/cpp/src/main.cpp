#include "core.h"
using shop::total; // =total
namespace eng = shop;
using Thing = shop::Item; // =Item
static int hidden() { return 1; } // !hidden
int use(const shop::Saver& s) { return s.save(); } // =Saver =save =Disk.save >Disk.save
int main() { // >TWICE >Disk.save
  total(1); // =total
  shop::total(1, 2); // =total
  eng::total(1); // =total
  int (*f)(int, int) = &shop::total; // =total
  f(1, 2);
  auto g = [](int a) { return total(a); }; // =total
  g(1);
  int m = TWICE(3); // =TWICE @total
  Thing th(1); // ?Item
  shop::Item it{2}; // =Item
  it.price += 1; // =price
  it.cost(); // =cost
  int (shop::Item::*pm)() const = &shop::Item::cost; // =Item =cost
  (it.*pm)();
  shop::Item::free().cost(); // =Item =free =cost
  shop::Disk d; // =Disk
  use(d);
  d.save(); // =Disk.save +save
  auto c = shop::Color::Red; // =Color =Red
  switch (c) {
    case shop::Color::Red: break; // =Color =Red
    default: break;
  }
  shop::Plain p = shop::One; // =Plain =One
  shop::pick(1); // =pick
  shop::pick<int>(1); // =pick
  shop::Box<int> b{1}; // =Box
  b.held = b.get(); // =held =get
  shop::Money mo = m; // =Money
  shop::over(1); // =over
  shop::over("a"); // -over
  shop::counter++; // =counter
  hidden(); // =hidden
#ifdef NEVER
  shop::total(9); // ~total
#endif
  return mo + p + th.price - th.price; // =price
}
