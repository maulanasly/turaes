import { test } from "node:test";
import assert from "node:assert/strict";
import { visitsByRegion } from "../../static/js/lib/visitors.js";

test("visits add up, unique visitors are the latest estimate", () => {
  const samples = [
    { region: "SG", visits: 1, uniques: 9 },
    { region: "ID", visits: 5, uniques: 40 },
    { region: "ID", visits: 2, uniques: 3 },
  ];
  assert.deepEqual(visitsByRegion(samples), [
    ["ID", { visits: 7, uniques: 3 }],
    ["SG", { visits: 1, uniques: 9 }],
  ]);
  assert.deepEqual(visitsByRegion([]), []);
});
