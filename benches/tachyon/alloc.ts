// Creation and discarding of many small objects: build record objects in batches, put them into an array, read the fields one by one to aggregate, then drop the whole batch at once.
// Covers: small-object allocation, field initialization, reading objects by array index, batch-level lifetime (a whole batch lives and dies together).
interface Rec {
  id: number;
  a: number;
  b: number;
  tag: number;
}

function makeRec(i: number): Rec {
  return { id: i, a: i * 3, b: i * 5, tag: i % 7 };
}

function batch(start: number, n: number, keep: number[]): number {
  const recs: Rec[] = [];
  for (let i = 0; i < n; i++) {
    recs.push(makeRec(start + i));
  }
  let acc = 0;
  for (let i = 0; i < n; i++) {
    const r = recs[i];
    if (r.tag === 3) {
      acc += r.a - r.b;
    } else {
      acc += r.id + r.tag;
    }
  }
  keep.push(acc);
  return acc;
}

const keep: number[] = [];
let total = 0;
for (let b = 0; b < 600000; b++) {
  total += batch(b * 64, 64, keep);
}

console.log("alloc", total % 1000000007, "keep", keep.length, "last", keep[keep.length - 1]);
