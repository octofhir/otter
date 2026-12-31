import { z } from "zod";

const airport = z.string().length(3);
const flight = z.object({
  date: z.string(),
  delay: z.number().int(),
  distance: z.number().int().positive(),
  origin: airport,
  destination: airport,
});
const batch = z.object({ flights: z.array(flight).min(1).max(64) });

function summarize(flights) {
  let miles = 0;
  let delay = 0;
  for (let i = 0; i < flights.length; i++) {
    miles += flights[i].distance;
    delay += flights[i].delay;
  }
  return { count: flights.length, miles, delay };
}

export function build(flights) {
  const byOrigin = new Map();
  for (let i = 0; i < flights.length; i++) {
    const item = flights[i];
    let bucket = byOrigin.get(item.origin);
    if (bucket === undefined) {
      bucket = [];
      byOrigin.set(item.origin, bucket);
    }
    bucket.push(item);
  }
  return {
    lookup(id) {
      return flights[Number(id)];
    },
    search(origin) {
      const matches = byOrigin.get(origin) ?? [];
      return { origin, ...summarize(matches), flights: matches.slice(0, 16) };
    },
    batch(input) {
      const result = batch.safeParse(input);
      if (!result.success) {
        const issues = result.error.issues.map(({ path, code }) => ({ path, code }));
        return { status: 422, body: { issues } };
      }
      return { status: 200, body: summarize(result.data.flights) };
    },
  };
}
