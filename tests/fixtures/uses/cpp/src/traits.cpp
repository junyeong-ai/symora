#include "traits.h"
template <> struct Traits<char> { static int size() { return 1; } }; // =Traits
template <> int measure<char>(char a) { return Traits<char>::size(); } // =measure =Traits
int traits() {
  Traits<int> kept; // =Traits
  int size = Traits<int*>::size() + Traits<long>::size(); // =Traits
  return size + measure(1) + measure('b'); // =measure
}
