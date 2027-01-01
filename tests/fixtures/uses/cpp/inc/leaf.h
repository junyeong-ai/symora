#pragma once
typedef struct leaf leaf; // =leaf
struct leaf { // !leaf
  leaf *up; // =leaf
  int kept;
};
typedef enum hue { PALE, DARK } hue; // !hue
int shade(const leaf *at); // =leaf
