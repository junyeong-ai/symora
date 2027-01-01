#pragma once
#include <string>
#include "early.h"
#define LIMIT 10 // ^LIMIT
#define TWICE(x) (shop::total(x) * 2) // ^TWICE ~total
namespace shop {
int total(int items, int rate = 0); // !total -rate
extern int counter; // !counter
struct Item { // !Item
  int price = 0; // !price
  explicit Item(int p) : price(p) {} // =price =Item
  int cost() const; // !cost
  static Item free() { return Item(0); } // !free =Item
};
class Saver { // !Saver
 public:
  virtual ~Saver() = default; // =Saver
  virtual int save() const = 0; // !save =Disk.save
};
class Disk : public Saver { // !Disk =Saver <Saver
 public:
  int save() const override { return 1; } // !Disk.save =save <save
};
enum class Color { Red, Blue }; // !Color !Red
enum Plain { One }; // !Plain !One
template <typename T> T pick(T a) { return a; } // !pick
template <typename T> struct Box { // !Box
  T held; // !held
  T get() const { return held; } // !get =held
};
using Money = int; // !Money
inline int over(int a) { return a; } // !over
inline int over(const std::string& a) { return 1; } // -over
}
