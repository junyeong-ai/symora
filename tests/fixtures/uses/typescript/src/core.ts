export const LIMIT = 10; // !LIMIT
export function total(items: number[], rate = 0): number { // !total !rate
  return items.length * (1 + rate) + LIMIT - LIMIT; // =rate =LIMIT
}
export interface Saver { // !Saver
  save(): number; // !save =Disk.save
  size?: number; // !size
}
export class Item { // !Item
  constructor(public price: number, readonly tag = "a") {} // !price
  cost(count = 1): number { // !cost
    return this.price * count; // =price
  }
  get label(): string { // !label
    return `${this.price}`; // =price
  }
  static free(): Item { // !free =Item
    return new Item(0); // =Item
  }
  static parse = (text: string) => new Item(Number(text)); // !parse =Item
  #secret = 1; // !#secret
  peek() {
    return this.#secret; // =#secret
  }
}
export class Base { // !Base
  shared = 1; // !shared =Child.shared
  run(): number { // !run
    return this.step(); // =step =Child.step
  }
  step(): number { // !step =Child.step
    return this.shared; // =shared =Child.shared
  }
}
export enum Color { Red = "r", // !Color !Red
  Blue = "b" }
export type Money = { amount: number }; // !Money !amount
export type Kind = "a" | "b"; // !Kind
export function pick(a: number): number; // !pick
export function pick(a: string): string; // !pick
export function pick(a: any) { return a; } // !pick
export let counter = 0; // !counter
export function bump() { counter++; return counter; } // =counter
export namespace Geo { // !Geo
  export const origin = 0; // !origin
}
export const api = { start() { return 1; }, // !api !start
  stop: () => 2 }; // !stop
export function deco(c: any, k?: any): any { return k ? undefined : c; } // !deco
function hidden() { return 1; } // !hidden
export { hidden as shown }; // =hidden
export default function main() { // !main -default
  return hidden(); // =hidden
}
