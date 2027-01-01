#pragma once
template <typename T> struct Traits { static int size() { return 0; } }; // !Traits
template <> struct Traits<int> { static int size() { return 4; } }; // =Traits
template <typename T> struct Traits<T*> { static int size() { return 8; } }; // =Traits
template <typename T> int measure(T a) { return Traits<T>::size(); } // !measure =Traits
template <> int measure<char>(char a); // =measure
