import * as ns from "./a.cjs";
import a from "./a.cjs";
export { ns };
export const read = () => ns;

a.x = 100;

it("should share a namespace when a named CommonJS export copies a value in a cycle", async () => {
  const entry = await import(/* webpackIgnore: true */ "./main.mjs");
  expect(entry.x).toBe(1);
  expect(entry.ns.x).toBe(100);
  expect(entry.mirror).toBe(entry.ns);
  expect(entry.read()).toBe(entry.ns);
});
