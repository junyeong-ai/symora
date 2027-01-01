import { total, Item } from "./core.ts"; // =total =Item
/** @param {Item} item */ // =Item
export function plain(item) {
  return item.cost() + total([1]); // =cost =total
}
export class Legacy { // !Legacy
  /** @returns {Legacy} */ // =Legacy
  open() { // !open
    return this;
  }
}
new Legacy().open().open(); // =Legacy =open
