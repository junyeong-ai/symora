#include <stdio.h>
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
