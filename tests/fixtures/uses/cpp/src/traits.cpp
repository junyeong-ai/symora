#include "traits.h"
template <> struct Traits<char> { static int size() { return 1; } }; // =Traits
template <> int measure<char>(char a) { return Traits<char>::size(); } // =measure =Traits
template <typename T> struct Ring { struct Item { Item(int a); }; }; // -Item
template <typename T> Ring<T>::Item::Item(int a) {} // -Item
template <typename T> struct hash { int of(T a) { return 1; } }; // !hash
template <> struct std::hash<Ring<int>> { int of() { return 2; } }; // -hash
int mixed = hash<int>().of(1); // =hash
int traits() {
  Traits<int> kept; // =Traits
  int size = Traits<int*>::size() + Traits<long>::size(); // =Traits
  return size + measure(1) + measure('b'); // =measure
}
