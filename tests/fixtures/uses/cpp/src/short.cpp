#include "core.h"
#include "short.h"
using shop::Item; // =Item
using shop::Color; // =Color
using shop::Saver; // =Saver
using shop::Box; // =Box
struct Tape : public Saver { // =Saver <Saver
  int save() const override { return 2; } // =save +Disk.save <save
};
int spend(const Item& it) { // =Item
  Item one(1); // =Item
  Box<Item> box{one}; // =Box =Item
  auto again = static_cast<const Item&>(it); // =Item
  return box.get().price + Item::free().cost(); // =get =price =Item =free =cost
}
Color paint() { return Color::Red; } // =Color =Red
#ifdef SHORT
Item left_out(); // ~Item
#else
Item taken_in(); // =Item
#endif
struct Shelf : app::Disk { // =Disk <Disk
  app::Disk held; // =Disk ?held
};
