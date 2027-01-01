import first from "./unnamed.ts"; // @default
export class Kit { // !Kit
  mend = () => 1; // !mend
}
export const kits = { unlock: () => 1 }; // !kits !unlock
export function all() { // >default >mend >unlock
  first(); // @default
  new Kit().mend(); // =Kit =mend
  kits.unlock(); // =kits =unlock
}
