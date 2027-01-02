/** Visits added up and the latest unique estimate per region, most visited
    first. `samples` is ordered by time, as the API returns it. */
export function visitsByRegion(samples) {
  const regions = new Map();
  for (const { region, visits, uniques } of samples) {
    const before = regions.get(region)?.visits ?? 0;
    regions.set(region, { visits: before + visits, uniques });
  }
  return [...regions.entries()].sort((a, b) => b[1].visits - a[1].visits);
}
