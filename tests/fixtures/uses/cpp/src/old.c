#include <stdio.h>
#include "leaf.h" // -leaf
struct node { // !node
  int val; // !val
  struct node *next; // =node
};
static int sum(struct node *n) { // !sum =node
  return n ? n->val + sum(n->next) : 0; // =val =sum
}
int entry(void) { // !entry
  struct node a = {.val = 1}; // =node =val
  return sum(&a); // =sum
}
int shade(const leaf *at) { // =leaf
  struct leaf own = *at; // =leaf
  enum hue one = PALE; // =hue
  hue other = one; // =hue
  return own.kept + (int)other;
}
