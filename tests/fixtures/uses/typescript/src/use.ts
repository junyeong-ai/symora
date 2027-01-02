import main, { total, Item, LIMIT as MAX, Color, Base, pick, counter, Geo, api, shown } from "./core.ts"; // =main =total =Item =LIMIT =Color =Base =pick =counter =Geo =api @hidden >pick
import * as core from "./core.ts";
import type { Saver, Money, Kind } from "./core.ts"; // =Saver =Money =Kind
import boot, { total as viaIndex, grandTotal, engine, boot as again } from "./index.ts"; // =total @main
import type { Store } from "./index.ts"; // @Saver
import { total as aliased } from "@/core.ts"; // =total

total([1], MAX); // =total @LIMIT
core.total([1]); // =total
core["total"]([1]); // =total
viaIndex([1]); // @total
grandTotal([1]); // @total
engine.total([1]); // =total
aliased([1]); // @total
main(); // =main
boot(); // @main
again(); // @main
core.default(); // @main -default
shown(); // @hidden
core.shown(); // @hidden
const table = { total, other: total }; // =total
table.total([1]); // ?total
type F = typeof total; // =total
const { total: taken } = core; // =total
taken([1]); // ?total

const it = new Item(3); // =Item
it.price += 1; // =price
it?.cost(2); // =cost
it["cost"](); // =cost
it.label; // =label
Item.free().cost(); // =Item =free =cost
Item.parse("1").price; // =Item =parse =price
const { price } = it; // =price
const { price: p } = it; // =price
const clone: Pick<Item, "price"> = { price }; // =Item =price
console.log(price, p, clone.price); // =price
function f({ price: q, cost }: Item) { return [q, cost]; } // =Item =price =cost
f(it);
type K = keyof Item; // =Item
const k: K = "price"; // ?price
it[k];

class Child extends Base { // =Base <Base
  override shared = 2; // !Child.shared =shared
  override step() { // !Child.step =step <step
    return super.step(); // =step =Child.step
  }
}
new Child().run(); // =run
new Child().step(); // =Child.step =step
const b: Base = new Child(); // =Base
b.step(); // =step =Child.step
class Disk implements Saver { // =Saver <Saver
  save() { return 1; } // !Disk.save =save <save
  size = 2; // =size
}
function store(s: Saver & Store) { return s.save() + (s.size ?? 0); } // =Saver =save =size =Disk.save
store(new Disk());
new Disk().save(); // =Disk.save =save
store({ save: () => 1, size: 3 }); // =save =size =Disk.save <save
const lit: Saver = { save() { return 1; } }; // =Saver =save =Disk.save <Saver <save
lit.save(); // =save =Disk.save

Color.Red; // =Color =Red
Color["Red"]; // =Color =Red
const c: Color.Red = Color.Red; // =Color =Red
const m: Money = { amount: 1 }; // =Money =amount
m.amount; // =amount
const kind: Kind = "a"; // =Kind
pick(1); // =pick
pick("a"); // =pick
counter; // =counter
core.counter; // =counter
Geo.origin; // =Geo =origin
api.start(); // =api =start
api.stop(); // =api =stop
const { start } = api; // =api =start
start(); // ?start
const later = await import("./core.ts");
later.total([1]); // =total
(await import("./core.ts")).total([1]); // =total
import("./core.ts").then(({ total: t }) => t([1])); // =total
declare const any: any;
if (globalThis.toString === undefined) any.cost(); // ~cost
export { total as last }; // =total
export { c, k, kind };
