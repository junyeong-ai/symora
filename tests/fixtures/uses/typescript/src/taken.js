import * as all from "./index.ts";
export const untyped = (item) => item.cost() + all.total([1]); // ~cost =total
