#include "core.h"
namespace shop {
int counter = 0; // !counter
int total(int items, int rate) { // !total !rate
  return items * (1 + rate) + LIMIT - LIMIT; // =rate =LIMIT
}
int Item::cost() const { return price; } // =Item =price !cost
}
